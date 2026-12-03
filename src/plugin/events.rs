use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use uuid::Uuid;

/// Execution priority for proxy event handlers (mirrors Vultrite's `EventPriority`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum EventPriority {
    Highest = 0,
    High = 1,
    #[default]
    Normal = 2,
    Low = 3,
    Lowest = 4,
    Monitor = 5,
}

/// Fired when a client pings the proxy in the Minecraft multiplayer server list.
///
/// Plugins can customize `motd`, `max_players`, `online_players`, and `version_name`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyPingEvent {
    pub peer_ip: IpAddr,
    pub protocol_version: i32,
    pub server_address: String,
    pub motd: String,
    pub max_players: u32,
    pub online_players: usize,
    pub version_name: String,
}

/// Fired right after `LoginStart` is decoded, before connecting to any backend server.
///
/// Plugins can set `cancelled = true` and `kick_reason` to block connections (bans,
/// whitelists, anti-bot, maintenance mode), or append signed Velocity forwarding
/// `forwarding_properties` (`(name, value, optional_signature)`) forwarded to Vultrite backends.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreLoginEvent {
    pub username: String,
    pub uuid: Uuid,
    pub peer_ip: IpAddr,
    pub protocol_version: i32,
    pub server_address: String,
    pub cancelled: bool,
    pub kick_reason: String,
    pub forwarding_properties: Vec<(String, String, Option<String>)>,
}

impl PreLoginEvent {
    pub fn cancel(&mut self, reason: impl Into<String>) {
        self.cancelled = true;
        self.kick_reason = reason.into();
    }
}

/// Fired right before the proxy dials a backend Vultrite server for a player.
///
/// Plugins can modify `target_server` to reroute the player (e.g., to a different lobby,
/// limbo, or game server) or cancel the connection with a custom `kick_reason`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerPreConnectEvent {
    pub username: String,
    pub uuid: Uuid,
    pub peer_ip: IpAddr,
    pub target_server: String,
    pub cancelled: bool,
    pub kick_reason: String,
}

impl ServerPreConnectEvent {
    pub fn cancel(&mut self, reason: impl Into<String>) {
        self.cancelled = true;
        self.kick_reason = reason.into();
    }
}

/// Fired when a player has successfully connected to a backend server through the proxy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerConnectedEvent {
    pub username: String,
    pub uuid: Uuid,
    pub peer_ip: IpAddr,
    pub backend_server: String,
}

/// Fired when a player disconnects from the proxy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerDisconnectEvent {
    pub username: String,
    pub uuid: Uuid,
    pub peer_ip: IpAddr,
    pub backend_server: String,
}
