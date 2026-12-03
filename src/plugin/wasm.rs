use crate::plugin::events::{
    EventPriority, PlayerConnectedEvent, PlayerDisconnectEvent, PreLoginEvent, ProxyPingEvent,
    ServerPreConnectEvent,
};
use crate::plugin::{
    LoaderError, PluginContext, PluginLoader, PluginMetadata, ProxyPlugin,
};
use std::any::Any;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};
use wasmtime::{Caller, Engine, Instance, Linker, Module, Store};

/// Host state attached to each sandboxed WASM plugin instance.
struct WasmHostState {
    plugin_name: String,
}

struct WasmInstanceHandle {
    store: Store<WasmHostState>,
    instance: Instance,
}

/// A sandboxed WebAssembly plugin loaded via `wasmtime`.
///
/// Supported optional WASM exports:
/// - `on_load() -> i32` (return 0 for Ok, non-zero for error)
/// - `on_unload()`
/// - `on_proxy_ping() -> i32`
/// - `on_pre_login() -> i32` (return 0 to allow, non-zero to cancel/kick)
/// - `on_server_pre_connect() -> i32` (return 0 to allow, non-zero to cancel/kick)
/// - `on_player_connected()`
/// - `on_player_disconnect()`
///
/// Host imports provided under module `"env"`:
/// - `vultrite_log(ptr: i32, len: i32)` — logs a UTF-8 message from linear memory.
pub struct WasmProxyPlugin {
    name: String,
    handle: Arc<Mutex<WasmInstanceHandle>>,
}

impl WasmProxyPlugin {
    fn call_i32_hook(handle: &Arc<Mutex<WasmInstanceHandle>>, export: &str) -> Option<i32> {
        let mut guard = handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let WasmInstanceHandle { store, instance } = &mut *guard;
        let func = instance.get_typed_func::<(), i32>(&mut *store, export).ok()?;
        match func.call(&mut *store, ()) {
            Ok(code) => Some(code),
            Err(err) => {
                warn!(export, "WASM plugin hook trapped: {err}");
                None
            }
        }
    }

    fn call_void_hook(handle: &Arc<Mutex<WasmInstanceHandle>>, export: &str) {
        let mut guard = handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let WasmInstanceHandle { store, instance } = &mut *guard;
        if let Ok(func) = instance.get_typed_func::<(), ()>(&mut *store, export)
            && let Err(err) = func.call(&mut *store, ())
        {
            warn!(export, "WASM plugin hook trapped: {err}");
        }
    }

    fn has_export(&self, export: &str) -> bool {
        let mut guard = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let WasmInstanceHandle { store, instance } = &mut *guard;
        instance.get_export(&mut *store, export).is_some()
    }
}

impl ProxyPlugin for WasmProxyPlugin {
    fn on_load(&self, ctx: &PluginContext) -> Result<(), String> {
        if let Some(code) = Self::call_i32_hook(&self.handle, "on_load")
            && code != 0
        {
            return Err(format!("WASM plugin '{}' on_load returned error code {code}", self.name));
        }

        if self.has_export("on_proxy_ping") {
            let handle = Arc::clone(&self.handle);
            ctx.on_proxy_ping(EventPriority::Normal, move |_ev: &mut ProxyPingEvent| {
                let _ = Self::call_i32_hook(&handle, "on_proxy_ping");
            });
        }

        if self.has_export("on_pre_login") {
            let handle = Arc::clone(&self.handle);
            let plugin_name = self.name.clone();
            ctx.on_pre_login(EventPriority::Normal, move |ev: &mut PreLoginEvent| {
                if let Some(code) = Self::call_i32_hook(&handle, "on_pre_login")
                    && code != 0
                {
                    ev.cancel(format!("§cDisconnected by plugin '{plugin_name}'."));
                }
            });
        }

        if self.has_export("on_server_pre_connect") {
            let handle = Arc::clone(&self.handle);
            let plugin_name = self.name.clone();
            ctx.on_server_pre_connect(
                EventPriority::Normal,
                move |ev: &mut ServerPreConnectEvent| {
                    if let Some(code) = Self::call_i32_hook(&handle, "on_server_pre_connect")
                        && code != 0
                    {
                        ev.cancel(format!("§cBackend connection blocked by plugin '{plugin_name}'."));
                    }
                },
            );
        }

        if self.has_export("on_player_connected") {
            let handle = Arc::clone(&self.handle);
            ctx.on_player_connected(
                EventPriority::Normal,
                move |_ev: &PlayerConnectedEvent| {
                    Self::call_void_hook(&handle, "on_player_connected");
                },
            );
        }

        if self.has_export("on_player_disconnect") {
            let handle = Arc::clone(&self.handle);
            ctx.on_player_disconnect(
                EventPriority::Normal,
                move |_ev: &PlayerDisconnectEvent| {
                    Self::call_void_hook(&handle, "on_player_disconnect");
                },
            );
        }

        Ok(())
    }

    fn on_unload(&self) {
        Self::call_void_hook(&self.handle, "on_unload");
    }
}

/// Loads sandboxed `.wasm` plugins using `wasmtime`, matching Vultrite's WASM plugin host.
pub struct WasmPluginLoader {
    engine: Engine,
}

impl WasmPluginLoader {
    pub fn new() -> Result<Self, LoaderError> {
        let engine = Engine::default();
        Ok(Self { engine })
    }

    /// Instantiates a WASM plugin directly from in-memory bytes (also used by unit tests).
    pub fn load_bytes(
        &self,
        name: String,
        bytes: &[u8],
    ) -> Result<(Arc<dyn ProxyPlugin>, PluginMetadata), LoaderError> {
        let module = Module::new(&self.engine, bytes)
            .map_err(|e| LoaderError::WasmLoad(e.to_string()))?;

        let mut linker = Linker::new(&self.engine);
        linker
            .func_wrap(
                "env",
                "vultrite_log",
                |mut caller: Caller<'_, WasmHostState>, ptr: i32, len: i32| {
                    if ptr < 0 || len <= 0 || len > 16 * 1024 {
                        return;
                    }
                    let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory())
                    else {
                        return;
                    };
                    let data = mem.data(&caller);
                    let start = ptr as usize;
                    let end = start.saturating_add(len as usize);
                    if let Some(slice) = data.get(start..end)
                        && let Ok(msg) = std::str::from_utf8(slice)
                    {
                        info!(plugin = %caller.data().plugin_name, "{msg}");
                    }
                },
            )
            .map_err(|e| LoaderError::WasmLoad(e.to_string()))?;

        let mut store = Store::new(
            &self.engine,
            WasmHostState {
                plugin_name: name.clone(),
            },
        );
        let instance = linker
            .instantiate(&mut store, &module)
            .map_err(|e| LoaderError::WasmLoad(e.to_string()))?;

        let metadata = PluginMetadata {
            name: name.clone(),
            version: "wasm".to_string(),
            authors: "WASM".to_string(),
            description: "Sandboxed WebAssembly proxy plugin".to_string(),
        };

        let plugin = Arc::new(WasmProxyPlugin {
            name,
            handle: Arc::new(Mutex::new(WasmInstanceHandle { store, instance })),
        });

        Ok((plugin, metadata))
    }
}

impl PluginLoader for WasmPluginLoader {
    fn can_load(&self, path: &Path) -> bool {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wasm"))
    }

    fn load(
        &self,
        path: &Path,
    ) -> Result<(Arc<dyn ProxyPlugin>, PluginMetadata, Box<dyn Any + Send + Sync>), LoaderError> {
        let bytes = std::fs::read(path).map_err(|e| LoaderError::WasmLoad(e.to_string()))?;
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("wasm-plugin")
            .to_string();
        let (plugin, metadata) = self.load_bytes(name, &bytes)?;
        Ok((plugin, metadata, Box::new(()) as Box<dyn Any + Send + Sync>))
    }

    fn runtime_name(&self) -> &'static str {
        "wasm"
    }
}
