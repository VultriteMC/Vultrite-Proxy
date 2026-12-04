use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// A named backend can expose either or both Minecraft editions.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ServerConfig {
    Legacy(String),
    Editions {
        java: Option<String>,
        bedrock: Option<String>,
    },
}

impl ServerConfig {
    pub fn java(&self) -> Option<&str> {
        match self {
            Self::Legacy(address) => Some(address),
            Self::Editions { java, .. } => java.as_deref(),
        }
    }

    pub fn bedrock(&self) -> Option<&str> {
        match self {
            Self::Legacy(_) => None,
            Self::Editions { bedrock, .. } => bedrock.as_deref(),
        }
    }
}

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
    /// Whether the Bedrock TCP signaling and UDP proxy listeners are enabled.
    pub enabled: bool,
    /// TCP/UDP address and port for Bedrock clients (default: `0.0.0.0:19132`).
    pub bind_address: String,
    /// Legacy backend override, used only if try_order has no grouped Bedrock address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_address: Option<String>,
    /// Idle session timeout in seconds before releasing a client's upstream UDP socket.
    pub session_timeout_secs: u64,
}

impl Default for BedrockProxyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind_address: "0.0.0.0:19132".to_string(),
            backend_address: None,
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
    /// Backend server map with optional Java and Bedrock addresses per name.
    pub servers: HashMap<String, ServerConfig>,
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
        servers.insert(
            "lobby".to_string(),
            ServerConfig::Editions {
                java: Some("127.0.0.1:25566".to_string()),
                bedrock: Some("127.0.0.1:19133".to_string()),
            },
        );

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
    /// Bedrock passthrough uses one backend for both signaling and UDP.
    pub fn bedrock_backend(&self) -> Result<String, String> {
        for name in &self.try_order {
            if let Some(address) = self.servers.get(name).and_then(ServerConfig::bedrock) {
                return Ok(address.to_string());
            }
        }
        self.bedrock.backend_address.clone().ok_or_else(|| {
            "Bedrock enabled but no Bedrock backend found in try_order; configure [servers.<name>].bedrock".to_string()
        })
    }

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
            && let Some(addr) = self.servers.get(forced_name).and_then(ServerConfig::java)
        {
            targets.push((forced_name.clone(), addr.to_string()));
        }

        for name in &self.try_order {
            if let Some(addr) = self.servers.get(name).and_then(ServerConfig::java)
                && !targets.iter().any(|(n, _)| n == name)
            {
                targets.push((name.clone(), addr.to_string()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_editions_route_independently() {
        let cfg: ProxyConfig = toml::from_str(
            r#"
            try_order = ["bedrock_only", "lobby", "survival"]
            [servers.bedrock_only]
            bedrock = "127.0.0.1:19134"
            [servers.lobby]
            java = "127.0.0.1:25566"
            bedrock = "127.0.0.1:19133"
            [servers.survival]
            java = "127.0.0.1:25567"
            [forced_hosts]
            "play.example.com" = "survival"
        "#,
        )
        .unwrap();
        assert_eq!(
            cfg.resolve_targets("PLAY.EXAMPLE.COM.\0extra"),
            vec![
                ("survival".into(), "127.0.0.1:25567".into()),
                ("lobby".into(), "127.0.0.1:25566".into()),
            ]
        );
        assert_eq!(cfg.bedrock_backend().unwrap(), "127.0.0.1:19134");
    }

    #[test]
    fn legacy_config_and_missing_bedrock() {
        let mut cfg: ProxyConfig = toml::from_str(
            r#"
            [servers]
            lobby = "localhost:25566"
            [bedrock]
            backend_address = "localhost:19133"
        "#,
        )
        .unwrap();
        assert_eq!(cfg.resolve_targets("")[0].1, "localhost:25566");
        assert_eq!(cfg.bedrock_backend().unwrap(), "localhost:19133");
        cfg.bedrock.backend_address = None;
        assert!(cfg.bedrock_backend().is_err());
    }

    #[test]
    fn defaults_round_trip_with_grouped_servers() {
        let serialized = toml::to_string_pretty(&ProxyConfig::default()).unwrap();
        assert!(serialized.contains("[servers.lobby]"));
        assert!(!serialized.contains("backend_address"));
        let cfg: ProxyConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(cfg.resolve_targets("")[0].1, "127.0.0.1:25566");
        assert_eq!(cfg.bedrock_backend().unwrap(), "127.0.0.1:19133");
    }
}
