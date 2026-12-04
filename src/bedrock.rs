//! Full Minecraft Bedrock Edition proxy supporting BOTH:
//! 1. **NetherNet HTTP Signaling (TCP)** — `GET /v1/ping`, `POST /v1/join/{network_id}` (WebRTC SDP),
//!    automatically rewriting backend ICE candidate ports to the proxy's public UDP port when needed.
//! 2. **NetherNet ICE / RakNet (UDP)** — per-client bidirectional UDP session forwarding with idle reaper.

use crate::config::BedrockProxyConfig;
use dashmap::DashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tracing::{info, warn};

struct BedrockSession {
    upstream: Arc<UdpSocket>,
    last_active: Arc<AtomicU64>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_port(addr: &str) -> Option<u16> {
    addr.rsplit(':').next()?.parse::<u16>().ok()
}

/// Starts both the Bedrock NetherNet TCP signaling proxy and UDP (ICE/RakNet) proxy on `config.bind_address`.
pub async fn spawn_bedrock_proxy(
    config: BedrockProxyConfig,
    backend_address: String,
) -> Result<(), String> {
    if !config.enabled {
        return Ok(());
    }

    let proxy_port = parse_port(&config.bind_address);
    let backend_port = parse_port(&backend_address);

    // 1. Bind NetherNet HTTP Signaling (TCP) on the same bind_address (e.g. 0.0.0.0:19132)
    let tcp_listener = TcpListener::bind(&config.bind_address).await.map_err(|e| {
        format!(
            "Failed to bind Bedrock NetherNet TCP {}: {e}",
            config.bind_address
        )
    })?;
    let tcp_backend = backend_address.clone();

    info!(
        "Bedrock NetherNet TCP signaling proxy listening on {} -> {}",
        config.bind_address, tcp_backend
    );

    tokio::spawn(async move {
        loop {
            let Ok((client, _peer)) = tcp_listener.accept().await else {
                continue;
            };
            let backend_addr = tcp_backend.clone();
            tokio::spawn(async move {
                handle_nethernet_tcp(client, &backend_addr, proxy_port, backend_port).await;
            });
        }
    });

    // 2. Bind Bedrock UDP (NetherNet WebRTC ICE + RakNet) on bind_address (e.g. 0.0.0.0:19132)
    let udp_listener = Arc::new(
        UdpSocket::bind(&config.bind_address)
            .await
            .map_err(|e| format!("Failed to bind Bedrock UDP {}: {e}", config.bind_address))?,
    );
    let udp_backend = backend_address;
    let timeout_secs = config.session_timeout_secs.max(15);

    info!(
        "Bedrock UDP (ICE/RakNet) proxy listening on {} -> {}",
        config.bind_address, udp_backend
    );

    let sessions: Arc<DashMap<SocketAddr, BedrockSession>> = Arc::new(DashMap::new());

    // Periodic idle session reaper
    let reaper_sessions = Arc::clone(&sessions);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            let cutoff = now_secs().saturating_sub(timeout_secs);
            reaper_sessions.retain(|_, s| s.last_active.load(Ordering::Relaxed) >= cutoff);
        }
    });

    // Main client -> backend UDP forward loop
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_535];
        loop {
            let Ok((len, client_addr)) = udp_listener.recv_from(&mut buf).await else {
                continue;
            };
            let now = now_secs();

            let upstream = if let Some(entry) = sessions.get(&client_addr) {
                entry.last_active.store(now, Ordering::Relaxed);
                Arc::clone(&entry.upstream)
            } else {
                let bind_any = if client_addr.is_ipv6() {
                    "[::]:0"
                } else {
                    "0.0.0.0:0"
                };
                let Ok(sock) = UdpSocket::bind(bind_any).await else {
                    continue;
                };
                if let Err(err) = sock.connect(&udp_backend).await {
                    warn!("Bedrock backend '{udp_backend}' unreachable: {err}");
                    continue;
                }
                let sock = Arc::new(sock);
                let last_active = Arc::new(AtomicU64::new(now));

                let pump_upstream = Arc::clone(&sock);
                let pump_listener = Arc::clone(&udp_listener);
                let pump_last = Arc::clone(&last_active);
                let pump_sessions = Arc::clone(&sessions);
                tokio::spawn(async move {
                    let mut reply_buf = vec![0u8; 65_535];
                    loop {
                        match tokio::time::timeout(
                            Duration::from_secs(timeout_secs),
                            pump_upstream.recv(&mut reply_buf),
                        )
                        .await
                        {
                            Ok(Ok(n)) if n > 0 => {
                                pump_last.store(now_secs(), Ordering::Relaxed);
                                let _ = pump_listener.send_to(&reply_buf[..n], client_addr).await;
                            }
                            _ => {
                                pump_sessions.remove(&client_addr);
                                break;
                            }
                        }
                    }
                });

                sessions.insert(
                    client_addr,
                    BedrockSession {
                        upstream: Arc::clone(&sock),
                        last_active,
                    },
                );
                sock
            };

            let _ = upstream.send(&buf[..len]).await;
        }
    });

    Ok(())
}

/// Forwards a Bedrock NetherNet HTTP signaling TCP connection to the backend server.
/// When the proxy and backend use different ports (e.g. `19132` -> `19133`), rewrites
/// SDP ICE candidate ports in the HTTP response body so Bedrock clients send ICE UDP
/// traffic to the proxy's UDP port.
async fn handle_nethernet_tcp(
    mut client: TcpStream,
    backend_addr: &str,
    proxy_port: Option<u16>,
    backend_port: Option<u16>,
) {
    let _ = client.set_nodelay(true);
    let Ok(mut backend) = TcpStream::connect(backend_addr).await else {
        warn!("Bedrock NetherNet TCP backend '{backend_addr}' unreachable");
        return;
    };
    let _ = backend.set_nodelay(true);

    // If proxy and backend share the exact same port (e.g. different hosts), raw passthrough suffices.
    let (Some(p_port), Some(b_port)) = (proxy_port, backend_port) else {
        let _ = copy_bidirectional(&mut client, &mut backend).await;
        return;
    };
    if p_port == b_port {
        let _ = copy_bidirectional(&mut client, &mut backend).await;
        return;
    }

    // Read single HTTP/1.x signaling request from client and forward to backend.
    let mut req_buf = vec![0u8; 65_536];
    let Ok(Ok(req_n)) =
        tokio::time::timeout(Duration::from_secs(10), client.read(&mut req_buf)).await
    else {
        return;
    };
    if req_n == 0 {
        return;
    }
    if backend.write_all(&req_buf[..req_n]).await.is_err() {
        return;
    }
    let _ = backend.shutdown().await;

    // Read full HTTP response from backend so we can rewrite SDP ICE candidate port & Content-Length.
    let mut resp_buf = Vec::with_capacity(8192);
    if tokio::time::timeout(Duration::from_secs(10), backend.read_to_end(&mut resp_buf))
        .await
        .is_err()
        || resp_buf.is_empty()
    {
        return;
    }

    let rewritten = rewrite_http_sdp_port(&resp_buf, b_port, p_port);
    let _ = client.write_all(&rewritten).await;
}

fn rewrite_http_sdp_port(raw: &[u8], backend_port: u16, proxy_port: u16) -> Vec<u8> {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return raw.to_vec();
    };
    let headers_raw = String::from_utf8_lossy(&raw[..split]);
    let body_raw = String::from_utf8_lossy(&raw[split + 4..]);

    let old_tok = format!(" {backend_port} typ ");
    let new_tok = format!(" {proxy_port} typ ");
    if !body_raw.contains(&old_tok) {
        return raw.to_vec();
    }

    let new_body = body_raw.replace(&old_tok, &new_tok);
    let mut new_headers = String::with_capacity(headers_raw.len() + 32);
    for (idx, line) in headers_raw.split("\r\n").enumerate() {
        if idx > 0 {
            new_headers.push_str("\r\n");
        }
        if line.to_ascii_lowercase().starts_with("content-length:") {
            new_headers.push_str(&format!("content-length: {}", new_body.len()));
        } else {
            new_headers.push_str(line);
        }
    }

    let mut out = Vec::with_capacity(new_headers.len() + 4 + new_body.len());
    out.extend_from_slice(new_headers.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(new_body.as_bytes());
    out
}
