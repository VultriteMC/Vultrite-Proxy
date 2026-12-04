//! High-performance UDP proxy for Minecraft Bedrock Edition (RakNet / NetherNet).
//!
//! Maintains one lightweight upstream UDP socket per connected Bedrock client address,
//! forwarding datagrams bidirectionally to the configured backend Bedrock server and
//! automatically reaping idle sessions.

use crate::config::BedrockProxyConfig;
use dashmap::DashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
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

/// Starts the Bedrock UDP proxy task in the background if `config.enabled` is true.
pub async fn spawn_bedrock_proxy(config: BedrockProxyConfig) -> Result<(), String> {
    if !config.enabled {
        return Ok(());
    }

    let listener = Arc::new(
        UdpSocket::bind(&config.bind_address)
            .await
            .map_err(|e| format!("Failed to bind Bedrock UDP {}: {e}", config.bind_address))?,
    );
    let backend_addr = config.backend_address.clone();
    let timeout_secs = config.session_timeout_secs.max(15);

    info!(
        "Bedrock UDP proxy listening on {} -> {}",
        config.bind_address, backend_addr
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
            let Ok((len, client_addr)) = listener.recv_from(&mut buf).await else {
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
                if let Err(err) = sock.connect(&backend_addr).await {
                    warn!("Bedrock backend '{backend_addr}' unreachable: {err}");
                    continue;
                }
                let sock = Arc::new(sock);
                let last_active = Arc::new(AtomicU64::new(now));

                // Spawn backend -> client reply pump for this Bedrock session
                let pump_upstream = Arc::clone(&sock);
                let pump_listener = Arc::clone(&listener);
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
