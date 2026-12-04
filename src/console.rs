//! Interactive Velocity-style console command runner for Vultrite Proxy.

use crate::config::ProxyConfig;
use crate::plugin::PluginManager;
use crate::proxy::ProxyState;
use std::io::{self, BufRead};
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Spawns a background stdin reader thread that forwards trimmed command lines into Tokio.
pub fn spawn_console_reader() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("vultrite-proxy-console".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break, // EOF (non-interactive / redirected stdin)
                    Ok(_) => {
                        let trimmed = line.trim().to_string();
                        if !trimmed.is_empty() && tx.send(trimmed).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .ok();
    rx
}

/// Executes a single console command. Returns `true` if the proxy should shut down (`end`/`stop`).
pub fn handle_console_command(
    raw_line: &str,
    config: &ProxyConfig,
    plugin_manager: &PluginManager,
    state: &ProxyState,
) -> bool {
    let trimmed = raw_line.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return false;
    }

    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next().unwrap_or_default().to_ascii_lowercase();

    match cmd.as_str() {
        "end" | "stop" | "shutdown" => {
            info!("Shutting down Vultrite Proxy...");
            return true;
        }
        "help" | "?" => {
            info!("=== Vultrite Proxy Console Commands ===");
            info!("  help              - Show this help message");
            info!("  plugins           - List loaded proxy plugins");
            info!("  servers | glist   - Show backend servers and online player count");
            info!("  end | stop        - Gracefully shut down the proxy");
            info!("  <plugin command>  - Forwarded to loaded proxy plugins (e.g. vlogin, unregister)");
        }
        "plugins" | "pl" => {
            let list = plugin_manager.loaded_plugins_info();
            if list.is_empty() {
                info!("Plugins (0): none");
            } else {
                let formatted: Vec<String> = list
                    .iter()
                    .map(|(name, ver, rt)| format!("{name} v{ver} [{rt}]"))
                    .collect();
                info!("Plugins ({}): {}", list.len(), formatted.join(", "));
            }
        }
        "servers" | "glist" => {
            let online = state.online_players.load(Ordering::Relaxed);
            info!(
                "Online players: {online}/{} | Configured backend servers ({}):",
                config.max_players,
                config.servers.len()
            );
            for (name, addr) in &config.servers {
                info!("  - {name} -> {addr}");
            }
        }
        _ => {
            if !plugin_manager.dispatch_console_command(trimmed) {
                warn!("Unknown command '{cmd}'. Type 'help' for a list of commands.");
            }
        }
    }

    false
}
