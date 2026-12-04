use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::signal;
use tracing::{error, info, warn};
use vultrite_proxy::bedrock::spawn_bedrock_proxy;
use vultrite_proxy::config::ProxyConfig;
use vultrite_proxy::console::{
    handle_console_command, init_logger_and_editor, spawn_console_reader,
};
use vultrite_proxy::plugin::PluginManager;
use vultrite_proxy::proxy::{ProxyState, handle_client};
use vultrite_proxy::security::ConnectionGuard;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() {
    let console_editor = init_logger_and_editor();

    let start = std::time::Instant::now();
    info!(
        "Starting Vultrite Proxy v{} (Rust / Tokio / mimalloc)",
        env!("CARGO_PKG_VERSION")
    );

    let config_path = Path::new("proxy.toml");
    let config = match ProxyConfig::load_or_create(config_path) {
        Ok(cfg) => Arc::new(cfg),
        Err(err) => {
            error!("Configuration error: {err}");
            std::process::exit(1);
        }
    };

    info!(
        "Forwarding mode: {:?} | Backends: {} | Max players: {} | Plugins: {}",
        config.forwarding_mode,
        config.servers.len(),
        config.max_players,
        if config.plugins.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );

    let plugin_manager = PluginManager::new(Arc::clone(&config), &config.plugins.directory);
    if config.plugins.enabled {
        plugin_manager.load_plugins();
    }

    let listener = match TcpListener::bind(&config.bind_address).await {
        Ok(l) => l,
        Err(err) => {
            error!("Failed to bind {}: {err}", config.bind_address);
            std::process::exit(1);
        }
    };

    if config.bedrock.enabled {
        let result = match config.bedrock_backend() {
            Ok(address) => spawn_bedrock_proxy(config.bedrock.clone(), address).await,
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            error!("Bedrock configuration/startup error: {err}");
            std::process::exit(1);
        }
    }

    let guard = ConnectionGuard::new(config.security.clone());
    let state = ProxyState::new(Arc::clone(&config), Arc::clone(&plugin_manager));

    // Periodic anti-DDoS rate-limit table cleanup
    let cleanup_guard = Arc::clone(&guard);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            interval.tick().await;
            cleanup_guard.purge_stale_rate_windows();
        }
    });

    info!(
        "Vultrite Proxy listening on {} (started in {}ms). Type 'help' for console commands.",
        config.bind_address,
        start.elapsed().as_millis()
    );

    let mut console_rx = spawn_console_reader(console_editor);

    loop {
        tokio::select! {
            _ = signal::ctrl_c() => {
                info!("Shutting down Vultrite Proxy...");
                plugin_manager.unload_all();
                break;
            }
            Some(line) = console_rx.recv() => {
                if handle_console_command(&line, &config, &plugin_manager, &state) {
                    plugin_manager.unload_all();
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let Some(lease) = guard.try_acquire(peer.ip()) else {
                            warn!(ip = %peer.ip(), "Connection rejected by security rate/concurrency limiter");
                            drop(stream);
                            continue;
                        };
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _lease = lease;
                            handle_client(stream, peer, state).await;
                        });
                    }
                    Err(err) => {
                        warn!("Accept error: {err}");
                    }
                }
            }
        }
    }
}
