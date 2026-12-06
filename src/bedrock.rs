//! Full Minecraft Bedrock Edition proxy supporting BOTH:
//! 1. **NetherNet HTTP Signaling (TCP)** — HTTP relay that advertises the proxy for WebRTC.
//! 2. **NetherNet ICE / RakNet (UDP)** — per-client bidirectional UDP session forwarding with idle reaper.

use crate::config::BedrockProxyConfig;
use dashmap::DashMap;
use hyper::http::uri::Authority;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::{TcpListener, UdpSocket, lookup_host};
use tracing::{info, warn};

#[path = "bedrock_signaling.rs"]
mod signaling;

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

/// Starts both the Bedrock NetherNet TCP signaling proxy and UDP (ICE/RakNet) proxy on `config.bind_address`.
pub async fn spawn_bedrock_proxy(
    config: BedrockProxyConfig,
    backend_address: String,
) -> Result<(), String> {
    if config.enabled {
        bind_bedrock_proxy(config, backend_address).await?;
    }
    Ok(())
}

async fn bind_bedrock_proxy(
    config: BedrockProxyConfig,
    backend_address: String,
) -> Result<SocketAddr, String> {
    let tcp_listener = TcpListener::bind(&config.bind_address).await.map_err(|e| {
        format!(
            "Failed to bind Bedrock NetherNet TCP {}: {e}",
            config.bind_address
        )
    })?;
    let listen_addr = tcp_listener.local_addr().map_err(|e| e.to_string())?;
    let udp_listener = Arc::new(
        UdpSocket::bind(listen_addr)
            .await
            .map_err(|e| format!("Failed to bind Bedrock UDP {listen_addr}: {e}"))?,
    );
    let tcp_backend = Arc::new(
        backend_address
            .parse::<Authority>()
            .ok()
            .filter(|address| address.port_u16().is_some())
            .ok_or_else(|| format!("Invalid Bedrock backend address '{backend_address}'"))?,
    );

    info!("Bedrock NetherNet TCP signaling proxy listening on {listen_addr} -> {tcp_backend}");

    tokio::spawn(async move {
        loop {
            let Ok((client, _peer)) = tcp_listener.accept().await else {
                continue;
            };
            let backend_addr = Arc::clone(&tcp_backend);
            tokio::spawn(async move {
                signaling::relay(client, backend_addr, listen_addr.port()).await;
            });
        }
    });

    let udp_backend = backend_address;
    let timeout_secs = config.session_timeout_secs.max(15);

    info!(
        "Bedrock UDP (ICE/RakNet) proxy listening on {} -> {}",
        listen_addr, udp_backend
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
                let sock = match connect_udp_backend(&udp_backend).await {
                    Ok(socket) => socket,
                    Err(error) => {
                        warn!(%error, "Bedrock UDP backend '{udp_backend}' unreachable");
                        continue;
                    }
                };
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

    Ok(listen_addr)
}

async fn connect_udp_backend(address: &str) -> std::io::Result<UdpSocket> {
    let mut last_error = std::io::Error::new(
        std::io::ErrorKind::AddrNotAvailable,
        "Bedrock backend did not resolve to an IP address",
    );
    for endpoint in lookup_host(address).await? {
        let bind = if endpoint.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        match UdpSocket::bind(bind).await {
            Ok(socket) => match socket.connect(endpoint).await {
                Ok(()) => return Ok(socket),
                Err(error) => last_error = error,
            },
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn advertises_proxy_address_and_relays_udp_between_different_ports() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend.local_addr().unwrap();
            let backend_udp = UdpSocket::bind(backend_addr).await.unwrap();
            let proxy_addr = bind_bedrock_proxy(
                BedrockProxyConfig {
                    enabled: true,
                    bind_address: "127.0.0.1:0".into(),
                    ..Default::default()
                },
                backend_addr.to_string(),
            )
            .await
            .unwrap();
            let sdp = format!(
                "v=0\r\na=fingerprint:sha-256 11:22\r\na=identity:test\r\na=candidate:1 1 udp 123 10.0.0.2 {} typ host\r\na=end-of-candidates\r\n",
                backend_addr.port(),
            );
            let backend_http = tokio::spawn(async move {
                let (mut stream, _) = backend.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(stream.read_u8().await.unwrap());
                }
                assert!(headers.starts_with(b"POST /v1/join/42 HTTP/1.1\r\n"));
                let mut offer = [0; 5];
                stream.read_exact(&mut offer).await.unwrap();
                assert_eq!(&offer, b"offer");

                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/sdp\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await.unwrap();
                for chunk in sdp.as_bytes().chunks(32) {
                    stream.write_all(format!("{:x}\r\n", chunk.len()).as_bytes()).await.unwrap();
                    stream.write_all(chunk).await.unwrap();
                    stream.write_all(b"\r\n").await.unwrap();
                }
                stream.write_all(b"0\r\n\r\n").await.unwrap();
            });
            let mut client = TcpStream::connect(proxy_addr).await.unwrap();
            let headers = format!(
                "POST /v1/join/42 HTTP/1.1\r\nHost: localhost:{}\r\nContent-Type: application/sdp\r\nContent-Length: 5\r\nConnection: close\r\n\r\n",
                proxy_addr.port(),
            );
            client.write_all(headers.as_bytes()).await.unwrap();
            tokio::task::yield_now().await;
            client.write_all(b"offer").await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            backend_http.await.unwrap();

            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
            let answer = response.split_once("\r\n\r\n").unwrap().1;
            assert!(answer.contains("a=fingerprint:sha-256 11:22\r\na=identity:test\r\n"));
            let candidate = answer.lines().find(|line| line.starts_with("a=candidate:")).unwrap();
            let fields = candidate.split_ascii_whitespace().collect::<Vec<_>>();
            let announced: SocketAddr = format!("{}:{}", fields[4], fields[5]).parse().unwrap();
            assert_eq!(announced, proxy_addr);

            let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            client_udp.send_to(b"ice", announced).await.unwrap();
            let mut buffer = [0; 16];
            let (length, relay) = backend_udp.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..length], b"ice");
            backend_udp.send_to(b"reply", relay).await.unwrap();
            let (length, sender) = client_udp.recv_from(&mut buffer).await.unwrap();
            assert_eq!(sender, proxy_addr);
            assert_eq!(&buffer[..length], b"reply");
        })
        .await
        .unwrap();
    }
}
