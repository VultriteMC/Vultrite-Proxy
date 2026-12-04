use crate::config::{ForwardingMode, ProxyConfig};
use crate::forwarding::{
    LoginPluginRequest, VELOCITY_PLAYER_INFO_CHANNEL, build_velocity_forwarding_data,
    encode_login_plugin_response,
};
use crate::plugin::PluginManager;
use crate::plugin::events::{
    PlayerConnectedEvent, PlayerDisconnectEvent, PreLoginEvent, ProxyPingEvent,
    ServerPreConnectEvent,
};
use crate::protocol::{
    Handshake, LoginStart, read_packet, send_login_disconnect, write_packet, write_string,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::copy_bidirectional;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tracing::{debug, info, warn};

pub struct ProxyState {
    pub config: Arc<ProxyConfig>,
    pub plugin_manager: Arc<PluginManager>,
    pub online_players: AtomicUsize,
    pub favicon: Option<String>,
}

impl ProxyState {
    pub fn new(config: Arc<ProxyConfig>, plugin_manager: Arc<PluginManager>) -> Arc<Self> {
        let favicon = load_server_icon();
        Arc::new(Self {
            config,
            plugin_manager,
            online_players: AtomicUsize::new(0),
            favicon,
        })
    }
}

/// Loads `server-icon.png` from the working directory (or next to the executable),
/// validating PNG format and exact 64x64 dimensions (transparent backgrounds supported).
fn load_server_icon() -> Option<String> {
    let candidates = [
        std::path::PathBuf::from("server-icon.png"),
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("server-icon.png")))
            .unwrap_or_default(),
    ];
    let path = candidates
        .into_iter()
        .find(|p| !p.as_os_str().is_empty() && p.is_file())?;
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(err) => {
            warn!("Failed to read '{}': {err}", path.display());
            return None;
        }
    };
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[0..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        warn!(
            "Invalid '{}': file must be a valid PNG image (64x64).",
            path.display()
        );
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width != 64 || height != 64 {
        warn!(
            "Invalid '{}': resolution is {}x{}, must be 64x64 pixels.",
            path.display(),
            width,
            height
        );
        return None;
    }
    info!("Loaded server-icon.png (64x64 PNG).");
    Some(format!("data:image/png;base64,{}", encode_base64(&bytes)))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

struct PlayerCountGuard {
    state: Arc<ProxyState>,
}

impl Drop for PlayerCountGuard {
    fn drop(&mut self) {
        self.state.online_players.fetch_sub(1, Ordering::Relaxed);
    }
}

pub async fn handle_client(mut client: TcpStream, peer: SocketAddr, state: Arc<ProxyState>) {
    let _ = client.set_nodelay(true);
    let max_pkt = state.config.security.max_handshake_packet_bytes;
    let hs_timeout = Duration::from_secs(state.config.security.handshake_timeout_secs.max(3));

    // 1. Read Minecraft Handshake packet (id = 0x00) with strict timeout
    let (pid, payload) = match timeout(hs_timeout, read_packet(&mut client, max_pkt)).await {
        Ok(Ok(pkt)) => pkt,
        _ => return,
    };
    if pid != 0x00 {
        return;
    }

    let Ok(handshake) = Handshake::decode(&payload) else {
        return;
    };

    // 2. Status Ping (next_state == 1)
    if handshake.next_state == 1 {
        handle_status(&mut client, peer, &handshake, &state, max_pkt, hs_timeout).await;
        return;
    }

    // 3. Login / Transfer (next_state == 2 or 3)
    if handshake.next_state != 2 && handshake.next_state != 3 {
        return;
    }

    // Read SLoginStart (packet_id = 0x00)
    let (login_pid, login_payload) =
        match timeout(hs_timeout, read_packet(&mut client, max_pkt)).await {
            Ok(Ok(pkt)) => pkt,
            _ => return,
        };
    if login_pid != 0x00 {
        return;
    }

    let Ok(login_start) = LoginStart::decode(&login_payload) else {
        let _ = send_login_disconnect(&mut client, "Invalid login packet.").await;
        return;
    };

    // 3b. Fire PreLoginEvent so plugins can ban, whitelist, or anti-bot filter connections
    let mut pre_login = PreLoginEvent {
        username: login_start.username.clone(),
        uuid: login_start.uuid,
        peer_ip: peer.ip(),
        protocol_version: handshake.protocol_version,
        server_address: handshake.server_address.clone(),
        cancelled: false,
        kick_reason: "§cDisconnected by proxy plugin.".to_string(),
        forwarding_properties: Vec::new(),
    };
    state.plugin_manager.fire_pre_login(&mut pre_login);
    if pre_login.cancelled {
        let _ = send_login_disconnect(&mut client, &pre_login.kick_reason).await;
        return;
    }

    // 4. Select & connect to the first reachable backend server (forced_hosts -> try_order)
    let mut targets = state.config.resolve_targets(&handshake.server_address);
    if targets.is_empty() {
        let _ = send_login_disconnect(&mut client, "No backend servers configured.").await;
        return;
    }

    // 4b. Fire ServerPreConnectEvent so plugins can reroute the player to another backend
    let default_target = targets[0].0.clone();
    let mut pre_connect = ServerPreConnectEvent {
        username: login_start.username.clone(),
        uuid: login_start.uuid,
        peer_ip: peer.ip(),
        target_server: default_target.clone(),
        cancelled: false,
        kick_reason: "§cCould not route to backend server.".to_string(),
    };
    state
        .plugin_manager
        .fire_server_pre_connect(&mut pre_connect);
    if pre_connect.cancelled {
        let _ = send_login_disconnect(&mut client, &pre_connect.kick_reason).await;
        return;
    }
    if pre_connect.target_server != default_target
        && let Some(override_addr) = state
            .config
            .servers
            .get(&pre_connect.target_server)
            .and_then(crate::config::ServerConfig::java)
    {
        targets.retain(|(name, _)| name != &pre_connect.target_server);
        targets.insert(
            0,
            (pre_connect.target_server.clone(), override_addr.to_string()),
        );
    }

    let mut backend_conn: Option<(String, TcpStream)> = None;
    for (name, addr) in &targets {
        match timeout(Duration::from_secs(5), TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                backend_conn = Some((name.clone(), stream));
                break;
            }
            Ok(Err(e)) => {
                warn!("Backend '{name}' ({addr}) unreachable: {e}");
            }
            Err(_) => {
                warn!("Backend '{name}' ({addr}) connection timed out");
            }
        }
    }

    let Some((backend_name, mut backend)) = backend_conn else {
        let _ = send_login_disconnect(
            &mut client,
            "§cUnable to connect to a server. Please try again later.",
        )
        .await;
        return;
    };

    // 5. Forward Handshake + Login Start to backend
    let backend_hs = handshake.encode();
    if write_packet(&mut backend, 0x00, &backend_hs).await.is_err()
        || write_packet(&mut backend, 0x00, &login_payload)
            .await
            .is_err()
    {
        let _ = send_login_disconnect(&mut client, "§cBackend handshake failed.").await;
        return;
    }

    // 6. If Velocity Modern Forwarding is enabled, intercept backend's `CLoginPluginRequest` (0x04)
    //    on `velocity:player_info` and answer with HMAC-SHA256 signed player info!
    if state.config.forwarding_mode == ForwardingMode::Modern {
        loop {
            let (b_pid, b_payload) =
                match timeout(hs_timeout, read_packet(&mut backend, max_pkt)).await {
                    Ok(Ok(pkt)) => pkt,
                    _ => {
                        let _ = send_login_disconnect(
                            &mut client,
                            "§cBackend closed connection during Velocity forwarding.",
                        )
                        .await;
                        return;
                    }
                };

            if b_pid == 0x04 {
                // CLoginPluginRequest
                if let Ok(req) = LoginPluginRequest::decode(&b_payload)
                    && req.channel == VELOCITY_PLAYER_INFO_CHANNEL
                {
                    let props: Vec<crate::forwarding::GameProfileProperty> = pre_login
                        .forwarding_properties
                        .iter()
                        .map(
                            |(name, value, signature)| crate::forwarding::GameProfileProperty {
                                name: name.clone(),
                                value: value.clone(),
                                signature: signature.clone(),
                            },
                        )
                        .collect();
                    match build_velocity_forwarding_data(
                        &state.config.forwarding_secret,
                        peer.ip(),
                        login_start.uuid,
                        &login_start.username,
                        &props,
                    ) {
                        Ok(signed) => {
                            let resp = encode_login_plugin_response(req.message_id, Some(&signed));
                            if write_packet(&mut backend, 0x02, &resp).await.is_err() {
                                return;
                            }
                            debug!(
                                player = %login_start.username,
                                ip = %peer.ip(),
                                backend = %backend_name,
                                "Velocity Modern Forwarding (HMAC-SHA256) completed"
                            );
                            break;
                        }
                        Err(err) => {
                            warn!("Velocity forwarding signing error: {err}");
                            let _ = send_login_disconnect(
                                &mut client,
                                "§cProxy forwarding configuration error.",
                            )
                            .await;
                            return;
                        }
                    }
                }
            }

            // Any other packet (e.g. SetCompression 0x03, LoginSuccess 0x02, Disconnect 0x00):
            // forward it directly to the client and exit forwarding loop!
            if write_packet(&mut client, b_pid, &b_payload).await.is_err() {
                return;
            }
            if b_pid == 0x00 {
                // Backend disconnected client
                return;
            }
            if b_pid == 0x02 {
                // Login Success already reached (backend had velocity disabled)
                break;
            }
        }
    }

    // 7. Track live player & enter high-speed bidirectional stream bridge!
    state.online_players.fetch_add(1, Ordering::Relaxed);
    let _player_guard = PlayerCountGuard {
        state: Arc::clone(&state),
    };

    info!(
        player = %login_start.username,
        ip = %peer.ip(),
        protocol = handshake.protocol_version,
        backend = %backend_name,
        "Connected via Vultrite Proxy"
    );

    state
        .plugin_manager
        .fire_player_connected(&PlayerConnectedEvent {
            username: login_start.username.clone(),
            uuid: login_start.uuid,
            peer_ip: peer.ip(),
            backend_server: backend_name.clone(),
        });

    let _ = copy_bidirectional(&mut client, &mut backend).await;

    state
        .plugin_manager
        .fire_player_disconnect(&PlayerDisconnectEvent {
            username: login_start.username.clone(),
            uuid: login_start.uuid,
            peer_ip: peer.ip(),
            backend_server: backend_name.clone(),
        });

    info!(
        player = %login_start.username,
        backend = %backend_name,
        "Disconnected from Vultrite Proxy"
    );
}

async fn handle_status(
    client: &mut TcpStream,
    peer: SocketAddr,
    handshake: &Handshake,
    state: &ProxyState,
    max_pkt: usize,
    hs_timeout: Duration,
) {
    // Expect SStatusRequest (id = 0x00)
    let Ok(Ok((0x00, _))) = timeout(hs_timeout, read_packet(client, max_pkt)).await else {
        return;
    };

    let mut ping_event = ProxyPingEvent {
        peer_ip: peer.ip(),
        protocol_version: handshake.protocol_version,
        server_address: handshake.server_address.clone(),
        motd: state.config.motd.clone(),
        max_players: state.config.max_players,
        online_players: state.online_players.load(Ordering::Relaxed),
        version_name: "Vultrite Proxy".to_string(),
    };
    state.plugin_manager.fire_proxy_ping(&mut ping_event);

    let mut status_val = serde_json::json!({
        "version": {
            "name": ping_event.version_name,
            "protocol": ping_event.protocol_version
        },
        "players": {
            "max": ping_event.max_players,
            "online": ping_event.online_players,
            "sample": []
        },
        "description": {
            "text": ping_event.motd
        }
    });
    if let Some(ref fav) = state.favicon {
        status_val["favicon"] = serde_json::Value::String(fav.clone());
    }
    let status_json = status_val.to_string();

    let mut payload = Vec::with_capacity(status_json.len() + 5);
    write_string(&status_json, &mut payload);
    if write_packet(client, 0x00, &payload).await.is_err() {
        return;
    }

    // Expect optional SPingRequest (id = 0x01) -> echo CPingResponse (id = 0x01)
    if let Ok(Ok((0x01, ping_payload))) = timeout(hs_timeout, read_packet(client, max_pkt)).await {
        let _ = write_packet(client, 0x01, &ping_payload).await;
    }
}
