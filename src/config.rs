use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ForwardingMode {
    /// Velocity Modern Forwarding (HMAC-SHA256 on `velocity:player_info`) — recommended for Vultrite.
    Modern,
    /// Raw transparent TCP passthrough without player-info forwarding.
    None,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// Maximum concurrent TCP connections allowed from a single IP address.
    pub max_connections_per_ip: usize,
    /// Maximum new connections per second allowed from a single IP address.
    pub connections_per_second_per_ip: u32,
    /// Timeout (in seconds) for completing handshake/login before disconnecting.
    pub handshake_timeout_secs: u64,
    /// Maximum allowed packet length (bytes) during handshake/login/status.
    pub max_handshake_packet_bytes: usize,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            max_connections_per_ip: 16,
            connections_per_second_per_ip: 20,
            handshake_timeout_secs: 15,
            max_handshake_packet_bytes: 32 * 1024,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct PluginsConfig {
    /// Whether the proxy plugin system (native `.dll`/`.so`/`.dylib` + `.wasm`) is enabled.
    pub enabled: bool,
    /// Directory where proxy plugins are loaded from (default: `"plugins"`).
    pub directory: String,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            directory: "plugins".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct BedrockProxyConfig {
    /// Whether the Bedrock Edition UDP proxy listener is enabled.
    pub enabled: bool,
    /// UDP address and port the proxy listens on for Bedrock clients (default: `0.0.0.0:19132`).
    pub bind_address: String,
    /// Backend Bedrock UDP server address (default: `127.0.0.1:19133`).
    pub backend_address: String,
    /// Idle session timeout in seconds before releasing a client's upstream UDP socket.
    pub session_timeout_secs: u64,
}

impl Default for BedrockProxyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind_address: "0.0.0.0:19132".to_string(),
            backend_address: "127.0.0.1:19133".to_string(),
            session_timeout_secs: 60,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ProxyConfig {
    /// Address and port the proxy listens on (default: `0.0.0.0:25565`).
    pub bind_address: String,
    /// MOTD displayed in the Minecraft server list.
    pub motd: String,
    /// Maximum player slots reported in server list status pings.
    pub max_players: u32,
    /// Player-info forwarding mode: `"modern"` (Velocity HMAC-SHA256) or `"none"`.
    pub forwarding_mode: ForwardingMode,
    /// Shared secret used to sign Velocity Modern Forwarding packets (must match `vultrite.toml`).
    pub forwarding_secret: String,
    /// Backend server map (`name = "host:port"`).
    pub servers: HashMap<String, String>,
    /// Ordered list of backend server names to try when a player connects.
    pub try_order: Vec<String>,
    /// Optional forced-hosts routing (`"play.example.com" = "survival"`).
    pub forced_hosts: HashMap<String, String>,
    /// Edge security and anti-flood settings.
    pub security: SecurityConfig,
    /// Native & WASM plugin loader settings.
    pub plugins: PluginsConfig,
    /// Bedrock Edition UDP proxy settings (RakNet / NetherNet passthrough).
    pub bedrock: BedrockProxyConfig,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        let mut servers = HashMap::new();
        servers.insert("lobby".to_string(), "127.0.0.1:25566".to_string());

        Self {
            bind_address: "0.0.0.0:25565".to_string(),
            motd: "§5§lVultrite Network §7- §fPowered by Vultrite Proxy".to_string(),
            max_players: 10000,
            forwarding_mode: ForwardingMode::Modern,
            forwarding_secret: generate_secret(32),
            servers,
            try_order: vec!["lobby".to_string()],
            forced_hosts: HashMap::new(),
            security: SecurityConfig::default(),
            plugins: PluginsConfig::default(),
            bedrock: BedrockProxyConfig::default(),
        }
    }
}

impl ProxyConfig {
    /// Loads `proxy.toml` from disk, or creates a new one with a random secure forwarding secret.
    pub fn load_or_create(path: &Path) -> Result<Self, String> {
        if path.exists() {
            let content = fs::read_to_string(path)
                .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
            let cfg: Self = toml::from_str(&content)
                .map_err(|e| format!("Failed to parse {}: {e}", path.display()))?;
            return Ok(cfg);
        }

        let cfg = Self::default();
        let serialized = toml::to_string_pretty(&cfg)
            .map_err(|e| format!("Failed to serialize default config: {e}"))?;
        fs::write(path, serialized)
            .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
        Ok(cfg)
    }

    /// Resolves the ordered list of backend socket addresses to try for a given requested hostname.
    pub fn resolve_targets(&self, server_address: &str) -> Vec<(String, String)> {
        let host = server_address
            .split('\0')
            .next()
            .unwrap_or(server_address)
            .trim_end_matches('.')
            .to_ascii_lowercase();

        let mut targets = Vec::new();
        if let Some(forced_name) = self.forced_hosts.get(&host)
            && let Some(addr) = self.servers.get(forced_name)
        {
            targets.push((forced_name.clone(), addr.clone()));
        }

        for name in &self.try_order {
            if let Some(addr) = self.servers.get(name)
                && !targets.iter().any(|(n, _)| n == name)
            {
                targets.push((name.clone(), addr.clone()));
            }
        }

        targets
    }
}

fn generate_secret(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}
