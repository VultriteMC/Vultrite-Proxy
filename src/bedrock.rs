//! Full Minecraft Bedrock Edition proxy supporting BOTH:
//! 1. **NetherNet HTTP Signaling (TCP)** — transparent relay of status and WebRTC SDP.
//! 2. **NetherNet ICE / RakNet (UDP)** — per-client bidirectional UDP session forwarding with idle reaper.

use crate::config::BedrockProxyConfig;
use dashmap::DashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::copy_bidirectional;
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

/// Starts both the Bedrock NetherNet TCP signaling proxy and UDP (ICE/RakNet) proxy on `config.bind_address`.
pub async fn spawn_bedrock_proxy(
    config: BedrockProxyConfig,
    backend_address: String,
) -> Result<(), String> {
    if !config.enabled {
        return Ok(());
    }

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
    let tcp_backend = backend_address.clone();

    info!("Bedrock NetherNet TCP signaling proxy listening on {listen_addr} -> {tcp_backend}");

    tokio::spawn(async move {
        loop {
            let Ok((client, _peer)) = tcp_listener.accept().await else {
                continue;
            };
            let backend_addr = tcp_backend.clone();
            tokio::spawn(async move {
                handle_nethernet_tcp(client, &backend_addr).await;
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

// The backend advertises the public UDP endpoint in its SDP answer.
async fn handle_nethernet_tcp(mut client: TcpStream, backend_addr: &str) {
    let _ = client.set_nodelay(true);
    let mut backend =
        match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(backend_addr)).await
        {
            Ok(Ok(backend)) => backend,
            Ok(Err(error)) => {
                warn!(%error, "Bedrock NetherNet TCP backend '{backend_addr}' unreachable");
                return;
            }
            Err(_) => {
                warn!("Timed out connecting to Bedrock NetherNet TCP backend '{backend_addr}'");
                return;
            }
        };
    let _ = backend.set_nodelay(true);
    if let Err(error) = copy_bidirectional(&mut client, &mut backend).await {
        tracing::debug!(%error, "Bedrock NetherNet TCP relay closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn relays_fragmented_nethernet_signaling_without_half_closing() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy.local_addr().unwrap();
            let backend_addr = backend.local_addr().unwrap().to_string();
            let relay = tokio::spawn(async move {
                let (client, _) = proxy.accept().await.unwrap();
                handle_nethernet_tcp(client, &backend_addr).await;
            });

            let mut client = TcpStream::connect(proxy_addr).await.unwrap();
            let (mut server, _) = backend.accept().await.unwrap();
            let headers =
                b"POST /v1/join/1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\n";
            client.write_all(headers).await.unwrap();
            let mut received_headers = vec![0; headers.len()];
            server.read_exact(&mut received_headers).await.unwrap();
            assert_eq!(received_headers.as_slice(), headers);

            client.write_all(b"offer").await.unwrap();
            let mut body = [0; 5];
            server.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"offer");

            let response = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nanswer";
            server.write_all(response).await.unwrap();
            let mut received_response = vec![0; response.len()];
            client.read_exact(&mut received_response).await.unwrap();
            assert_eq!(received_response.as_slice(), response);
            drop(server);
            drop(client);
            relay.await.unwrap();
        })
        .await
        .unwrap();
    }
}
