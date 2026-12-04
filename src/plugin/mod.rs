pub mod events;
pub mod native;
pub mod wasm;

use crate::config::ProxyConfig;
use crate::plugin::events::{
    EventPriority, PlayerConnectedEvent, PlayerDisconnectEvent, PreLoginEvent, ProxyPingEvent,
    ServerPreConnectEvent,
};
use crate::plugin::native::NativePluginLoader;
use crate::plugin::wasm::WasmPluginLoader;
use std::any::Any;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use thiserror::Error;
use tracing::{error, info, warn};

/// Bump whenever the native proxy plugin ABI changes incompatibly.
pub const PLUGIN_API_VERSION: u32 = 1;

/// Metadata describing a loaded Vultrite Proxy plugin (mirrors Vultrite's `PluginMetadata`).
#[derive(Debug, Clone)]
pub struct PluginMetadata {
    pub name: String,
    pub version: String,
    pub authors: String,
    pub description: String,
}

/// Errors produced when loading a plugin.
#[derive(Debug, Error)]
pub enum LoaderError {
    #[error("Failed to load dynamic library: {0}")]
    LibraryLoad(String),
    #[error("Plugin missing `VULTRITE_PROXY_API_VERSION` symbol")]
    ApiVersionMissing,
    #[error("Plugin API version mismatch (plugin={plugin_version}, proxy={proxy_version})")]
    ApiVersionMismatch {
        plugin_version: u32,
        proxy_version: u32,
    },
    #[error("Plugin missing `METADATA` symbol")]
    MetadataMissing,
    #[error("Plugin missing `plugin` entrypoint symbol")]
    EntrypointMissing,
    #[error("Failed to load WASM plugin: {0}")]
    WasmLoad(String),
}

/// Core trait implemented by native Rust and WASM proxy plugins.
pub trait ProxyPlugin: Send + Sync {
    /// Called once when the plugin is loaded. Register event handlers via `ctx`.
    fn on_load(&self, ctx: &PluginContext) -> Result<(), String>;

    /// Called when the proxy shuts down or unloads the plugin.
    fn on_unload(&self) {}
}

/// Pluggable backend loader (`NativePluginLoader`, `WasmPluginLoader`, etc.).
pub trait PluginLoader: Send + Sync {
    fn can_load(&self, path: &Path) -> bool;
    fn load(
        &self,
        path: &Path,
    ) -> Result<(Arc<dyn ProxyPlugin>, PluginMetadata, Box<dyn Any + Send + Sync>), LoaderError>;
    fn runtime_name(&self) -> &'static str;
}

type PingHandler = (EventPriority, Arc<dyn Fn(&mut ProxyPingEvent) + Send + Sync>);
type PreLoginHandler = (EventPriority, Arc<dyn Fn(&mut PreLoginEvent) + Send + Sync>);
type PreConnectHandler = (
    EventPriority,
    Arc<dyn Fn(&mut ServerPreConnectEvent) + Send + Sync>,
);
type ConnectedHandler = (
    EventPriority,
    Arc<dyn Fn(&PlayerConnectedEvent) + Send + Sync>,
);
type DisconnectHandler = (
    EventPriority,
    Arc<dyn Fn(&PlayerDisconnectEvent) + Send + Sync>,
);
type ConsoleCommandHandler = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Default)]
struct EventRegistry {
    proxy_ping: Vec<PingHandler>,
    pre_login: Vec<PreLoginHandler>,
    server_pre_connect: Vec<PreConnectHandler>,
    player_connected: Vec<ConnectedHandler>,
    player_disconnect: Vec<DisconnectHandler>,
    console_commands: Vec<ConsoleCommandHandler>,
}

struct LoadedPlugin {
    metadata: PluginMetadata,
    runtime: &'static str,
    instance: Arc<dyn ProxyPlugin>,
    /// Keeps the native `Library` (or loader handle) alive for the lifetime of the plugin.
    _loader_data: Box<dyn Any + Send + Sync>,
}

/// Context passed to `ProxyPlugin::on_load` for registering event listeners and inspecting proxy config.
#[derive(Clone)]
pub struct PluginContext {
    plugin_name: String,
    data_folder: PathBuf,
    config: Arc<ProxyConfig>,
    events: Arc<RwLock<EventRegistry>>,
}

impl PluginContext {
    /// Returns the plugin's own name.
    pub fn plugin_name(&self) -> &str {
        &self.plugin_name
    }

    /// Returns (and creates on demand) this plugin's dedicated data directory (`plugins/<name>/`).
    pub fn data_folder(&self) -> PathBuf {
        let _ = fs::create_dir_all(&self.data_folder);
        self.data_folder.clone()
    }

    /// Opens a database configured via [`crate::db::DatabaseConfig`] (defaults to SQLite inside the plugin data folder).
    pub fn open_database(
        &self,
        config: &crate::db::DatabaseConfig,
    ) -> Result<crate::db::Database, crate::db::DbError> {
        let folder = self.data_folder();
        crate::db::Database::connect(config, &folder)
    }

    /// Registers a console command handler (Velocity-style). Return `true` if handled.
    pub fn on_console_command<F>(&self, handler: F)
    where
        F: Fn(&str) -> bool + Send + Sync + 'static,
    {
        let mut reg = self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.console_commands.push(Arc::new(handler));
    }

    /// Read-only access to the proxy configuration.
    pub fn config(&self) -> &ProxyConfig {
        &self.config
    }

    /// Register a handler for `ProxyPingEvent` (customize MOTD, player count, version string).
    pub fn on_proxy_ping<F>(&self, priority: EventPriority, handler: F)
    where
        F: Fn(&mut ProxyPingEvent) + Send + Sync + 'static,
    {
        let mut reg = self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.proxy_ping.push((priority, Arc::new(handler)));
        reg.proxy_ping.sort_by_key(|(p, _)| *p);
    }

    /// Register a handler for `PreLoginEvent` (allow or cancel incoming logins).
    pub fn on_pre_login<F>(&self, priority: EventPriority, handler: F)
    where
        F: Fn(&mut PreLoginEvent) + Send + Sync + 'static,
    {
        let mut reg = self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.pre_login.push((priority, Arc::new(handler)));
        reg.pre_login.sort_by_key(|(p, _)| *p);
    }

    /// Register a handler for `ServerPreConnectEvent` (reroute or cancel backend connections).
    pub fn on_server_pre_connect<F>(&self, priority: EventPriority, handler: F)
    where
        F: Fn(&mut ServerPreConnectEvent) + Send + Sync + 'static,
    {
        let mut reg = self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.server_pre_connect.push((priority, Arc::new(handler)));
        reg.server_pre_connect.sort_by_key(|(p, _)| *p);
    }

    /// Register a handler for `PlayerConnectedEvent`.
    pub fn on_player_connected<F>(&self, priority: EventPriority, handler: F)
    where
        F: Fn(&PlayerConnectedEvent) + Send + Sync + 'static,
    {
        let mut reg = self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.player_connected.push((priority, Arc::new(handler)));
        reg.player_connected.sort_by_key(|(p, _)| *p);
    }

    /// Register a handler for `PlayerDisconnectEvent`.
    pub fn on_player_disconnect<F>(&self, priority: EventPriority, handler: F)
    where
        F: Fn(&PlayerDisconnectEvent) + Send + Sync + 'static,
    {
        let mut reg = self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.player_disconnect.push((priority, Arc::new(handler)));
        reg.player_disconnect.sort_by_key(|(p, _)| *p);
    }
}

/// Manages plugin discovery, loading (native `.dll`/`.so`/`.dylib` + `.wasm`), lifecycle, and event dispatch.
pub struct PluginManager {
    config: Arc<ProxyConfig>,
    plugins_dir: PathBuf,
    loaders: Vec<Box<dyn PluginLoader>>,
    plugins: RwLock<Vec<LoadedPlugin>>,
    events: Arc<RwLock<EventRegistry>>,
}

impl PluginManager {
    pub fn new(config: Arc<ProxyConfig>, plugins_dir: impl Into<PathBuf>) -> Arc<Self> {
        let mut loaders: Vec<Box<dyn PluginLoader>> = vec![Box::new(NativePluginLoader)];
        match WasmPluginLoader::new() {
            Ok(wasm_loader) => loaders.push(Box::new(wasm_loader)),
            Err(err) => warn!("Failed to initialize WASM plugin loader: {err}"),
        }

        Arc::new(Self {
            config,
            plugins_dir: plugins_dir.into(),
            loaders,
            plugins: RwLock::new(Vec::new()),
            events: Arc::new(RwLock::new(EventRegistry::default())),
        })
    }

    /// Scans `plugins/` and loads all supported native and WASM plugins.
    pub fn load_plugins(&self) {
        if !self.plugins_dir.exists()
            && let Err(err) = fs::create_dir_all(&self.plugins_dir)
        {
            warn!(
                "Could not create plugins directory '{}': {err}",
                self.plugins_dir.display()
            );
            return;
        }

        let entries = match fs::read_dir(&self.plugins_dir) {
            Ok(entries) => entries,
            Err(err) => {
                warn!(
                    "Could not read plugins directory '{}': {err}",
                    self.plugins_dir.display()
                );
                return;
            }
        };

        info!(
            "Loading plugins from '{}'...",
            self.plugins_dir.display()
        );
        let all_started = std::time::Instant::now();
        let mut loaded_count = 0usize;
        let mut failed_count = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(loader) = self.loaders.iter().find(|l| l.can_load(&path)) else {
                continue;
            };

            match loader.load(&path) {
                Ok((instance, metadata, loader_data)) => {
                    info!(
                        "[{}] Loading {} v{} ({})...",
                        metadata.name,
                        metadata.name,
                        metadata.version,
                        loader.runtime_name()
                    );
                    let ctx = PluginContext {
                        plugin_name: metadata.name.clone(),
                        data_folder: self.plugins_dir.join(&metadata.name),
                        config: Arc::clone(&self.config),
                        events: Arc::clone(&self.events),
                    };
                    info!(
                        "[{}] Enabling {} v{}...",
                        metadata.name, metadata.name, metadata.version
                    );
                    let started = std::time::Instant::now();
                    match instance.on_load(&ctx) {
                        Ok(()) => {
                            info!(
                                "[{}] Enabled {} v{} ({}ms)",
                                metadata.name,
                                metadata.name,
                                metadata.version,
                                started.elapsed().as_millis()
                            );
                            self.plugins
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(LoadedPlugin {
                                    metadata,
                                    runtime: loader.runtime_name(),
                                    instance,
                                    _loader_data: loader_data,
                                });
                            loaded_count += 1;
                        }
                        Err(err) => {
                            error!(
                                "[{}] Failed to enable {} v{}: {err}",
                                metadata.name, metadata.name, metadata.version
                            );
                            failed_count += 1;
                        }
                    }
                }
                Err(err) => {
                    error!(
                        file = %path.display(),
                        "Failed to load proxy plugin: {err}"
                    );
                    failed_count += 1;
                }
            }
        }

        info!(
            "Plugins initialized: {loaded_count} enabled, {failed_count} failed ({}ms).",
            all_started.elapsed().as_millis()
        );
    }

    /// Registers an in-process Rust plugin directly (useful for built-in plugins and tests).
    pub fn register_plugin(
        &self,
        metadata: PluginMetadata,
        plugin: Arc<dyn ProxyPlugin>,
    ) -> Result<(), String> {
        let ctx = PluginContext {
            plugin_name: metadata.name.clone(),
            data_folder: self.plugins_dir.join(&metadata.name),
            config: Arc::clone(&self.config),
            events: Arc::clone(&self.events),
        };
        plugin.on_load(&ctx)?;
        self.plugins
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(LoadedPlugin {
                metadata,
                runtime: "builtin",
                instance: plugin,
                _loader_data: Box::new(()),
            });
        Ok(())
    }

    /// Returns metadata + runtime name for all currently loaded plugins.
    pub fn loaded_plugins(&self) -> Vec<(PluginMetadata, &'static str)> {
        self.plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|p| (p.metadata.clone(), p.runtime))
            .collect()
    }

    /// Dispatches a raw console command line to registered plugin handlers.
    /// Returns `true` if any plugin handled the command.
    pub fn dispatch_console_command(&self, command_line: &str) -> bool {
        let handlers: Vec<ConsoleCommandHandler> = {
            let reg = self
                .events
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.console_commands.clone()
        };
        for handler in handlers {
            if handler(command_line) {
                return true;
            }
        }
        false
    }

    /// Returns metadata of all currently loaded plugins `(name, version, runtime)`.
    pub fn loaded_plugins_info(&self) -> Vec<(String, String, &'static str)> {
        self.plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|p| (p.metadata.name.clone(), p.metadata.version.clone(), p.runtime))
            .collect()
    }

    /// Unloads all plugins cleanly on proxy shutdown.
    pub fn unload_all(&self) {
        let plugins: Vec<LoadedPlugin> = {
            let mut guard = self
                .plugins
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for plugin in plugins.into_iter().rev() {
            info!(plugin = %plugin.metadata.name, "Unloading proxy plugin");
            plugin.instance.on_unload();
        }
    }

    pub fn fire_proxy_ping(&self, event: &mut ProxyPingEvent) {
        let handlers: Vec<_> = self
            .events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .proxy_ping
            .iter()
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for handler in handlers {
            handler(event);
        }
    }

    pub fn fire_pre_login(&self, event: &mut PreLoginEvent) {
        let handlers: Vec<_> = self
            .events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pre_login
            .iter()
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for handler in handlers {
            handler(event);
        }
    }

    pub fn fire_server_pre_connect(&self, event: &mut ServerPreConnectEvent) {
        let handlers: Vec<_> = self
            .events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .server_pre_connect
            .iter()
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for handler in handlers {
            handler(event);
        }
    }

    pub fn fire_player_connected(&self, event: &PlayerConnectedEvent) {
        let handlers: Vec<_> = self
            .events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .player_connected
            .iter()
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for handler in handlers {
            handler(event);
        }
    }

    pub fn fire_player_disconnect(&self, event: &PlayerDisconnectEvent) {
        let handlers: Vec<_> = self
            .events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .player_disconnect
            .iter()
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for handler in handlers {
            handler(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use uuid::Uuid;

    struct MotdAndRoutePlugin;

    impl ProxyPlugin for MotdAndRoutePlugin {
        fn on_load(&self, ctx: &PluginContext) -> Result<(), String> {
            ctx.on_proxy_ping(EventPriority::Normal, |ev| {
                ev.motd = "Custom Plugin MOTD".to_string();
                ev.max_players = 500;
            });
            ctx.on_pre_login(EventPriority::High, |ev| {
                if ev.username == "BannedUser" {
                    ev.cancel("You are banned!");
                }
            });
            ctx.on_server_pre_connect(EventPriority::Normal, |ev| {
                if ev.username == "VipPlayer" {
                    ev.target_server = "vip".to_string();
                }
            });
            Ok(())
        }
    }

    #[test]
    fn native_plugin_events_work_with_priority() {
        let cfg = Arc::new(ProxyConfig::default());
        let pm = PluginManager::new(cfg, std::env::temp_dir().join("vultrite-proxy-test-plugins"));
        pm.register_plugin(
            PluginMetadata {
                name: "test-plugin".to_string(),
                version: "1.0.0".to_string(),
                authors: "Vultrite".to_string(),
                description: "Unit test plugin".to_string(),
            },
            Arc::new(MotdAndRoutePlugin),
        )
        .expect("register plugin");

        assert_eq!(pm.loaded_plugins().len(), 1);

        let mut ping = ProxyPingEvent {
            peer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            protocol_version: 770,
            server_address: "localhost".to_string(),
            motd: "Default".to_string(),
            max_players: 100,
            online_players: 5,
            version_name: "Vultrite Proxy".to_string(),
        };
        pm.fire_proxy_ping(&mut ping);
        assert_eq!(ping.motd, "Custom Plugin MOTD");
        assert_eq!(ping.max_players, 500);

        let mut banned = PreLoginEvent {
            username: "BannedUser".to_string(),
            uuid: Uuid::new_v4(),
            peer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            protocol_version: 770,
            server_address: "localhost".to_string(),
            cancelled: false,
            kick_reason: String::new(),
            forwarding_properties: Vec::new(),
        };
        pm.fire_pre_login(&mut banned);
        assert!(banned.cancelled);
        assert_eq!(banned.kick_reason, "You are banned!");

        let mut route = ServerPreConnectEvent {
            username: "VipPlayer".to_string(),
            uuid: Uuid::new_v4(),
            peer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            target_server: "lobby".to_string(),
            cancelled: false,
            kick_reason: String::new(),
        };
        pm.fire_server_pre_connect(&mut route);
        assert_eq!(route.target_server, "vip");
    }

    #[test]
    fn wasm_plugin_loader_executes_pre_login_hook() {
        // Minimal valid WASM binary exporting:
        //   (func (export "on_load") (result i32) i32.const 0)
        //   (func (export "on_pre_login") (result i32) i32.const 1)
        const WASM_BYTES: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, // magic \0asm
            0x01, 0x00, 0x00, 0x00, // version 1
            // Type section (1): 1 type: () -> i32
            0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f,
            // Function section (3): 2 funcs of type 0
            0x03, 0x03, 0x02, 0x00, 0x00,
            // Export section (7): "on_load" -> func 0, "on_pre_login" -> func 1
            0x07, 0x1a, 0x02,
            0x07, b'o', b'n', b'_', b'l', b'o', b'a', b'd', 0x00, 0x00,
            0x0c, b'o', b'n', b'_', b'p', b'r', b'e', b'_', b'l', b'o', b'g', b'i', b'n', 0x00, 0x01,
            // Code section (10): func 0 returns 0, func 1 returns 1
            0x0a, 0x0b, 0x02,
            0x04, 0x00, 0x41, 0x00, 0x0b,
            0x04, 0x00, 0x41, 0x01, 0x0b,
        ];

        let cfg = Arc::new(ProxyConfig::default());
        let pm = PluginManager::new(cfg, std::env::temp_dir().join("vultrite-proxy-wasm-test"));
        let loader = WasmPluginLoader::new().expect("wasm loader");
        let (plugin, meta) = loader
            .load_bytes("anti-bot-wasm".to_string(), WASM_BYTES)
            .expect("load wasm bytes");
        pm.register_plugin(meta, plugin).expect("register wasm plugin");

        let mut pre = PreLoginEvent {
            username: "Bot123".to_string(),
            uuid: Uuid::new_v4(),
            peer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            protocol_version: 770,
            server_address: "localhost".to_string(),
            cancelled: false,
            kick_reason: String::new(),
            forwarding_properties: Vec::new(),
        };
        pm.fire_pre_login(&mut pre);
        assert!(pre.cancelled);
        assert!(pre.kick_reason.contains("anti-bot-wasm"));
    }
}
