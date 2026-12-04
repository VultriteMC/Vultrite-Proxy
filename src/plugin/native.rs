use crate::plugin::events::{EventPriority, PreLoginEvent, ServerPreConnectEvent};
use crate::plugin::{
    LoaderError, PLUGIN_API_VERSION, PluginContext, PluginLoader, PluginMetadata, ProxyPlugin,
};
use libloading::Library;
use std::any::Any;
use std::ffi::c_void;
use std::path::Path;
use std::slice;
use std::sync::Arc;

/// ABI-safe static metadata exported by native `.dll`/`.so`/`.dylib` plugins (`PROXY_METADATA` or `METADATA`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativePluginMetadata {
    pub name: &'static str,
    pub version: &'static str,
    pub authors: &'static str,
    pub description: &'static str,
}

impl From<NativePluginMetadata> for PluginMetadata {
    fn from(m: NativePluginMetadata) -> Self {
        Self {
            name: m.name.to_string(),
            version: m.version.to_string(),
            authors: m.authors.to_string(),
            description: m.description.to_string(),
        }
    }
}

/// Pure C-ABI event callbacks registered by native proxy plugins.
/// All heap allocations happen on the host side (`vultrite-proxy.exe`) — zero cross-allocator drops!
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProxyPluginCallbacks {
    pub on_pre_login: Option<
        extern "C" fn(
            ev: *mut c_void,
            username: *const u8,
            username_len: usize,
            uuid: *const u8,
            uuid_len: usize,
            ip: *const u8,
            ip_len: usize,
            protocol_version: i32,
        ),
    >,
    pub on_server_pre_connect: Option<
        extern "C" fn(
            ev: *mut c_void,
            username: *const u8,
            username_len: usize,
            target_server: *const u8,
            target_server_len: usize,
        ),
    >,
    pub on_player_disconnect: Option<extern "C" fn(username: *const u8, username_len: usize)>,
    pub on_console_command: Option<extern "C" fn(cmd: *const u8, cmd_len: usize) -> u8>,
}

/// Pure C-ABI host vtable passed from `vultrite-proxy.exe` into `proxy_plugin_init`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProxyPluginHostApi {
    pub ctx: *const c_void,
    pub get_data_folder: extern "C" fn(ctx: *const c_void, out_buf: *mut u8, out_cap: usize) -> usize,
    pub pre_login_cancel: extern "C" fn(ev: *mut c_void, reason: *const u8, reason_len: usize),
    pub pre_login_add_property: extern "C" fn(
        ev: *mut c_void,
        name: *const u8,
        name_len: usize,
        value: *const u8,
        value_len: usize,
    ),
    pub pre_connect_set_target: extern "C" fn(ev: *mut c_void, target: *const u8, target_len: usize),
    pub register_callbacks: extern "C" fn(ctx: *const c_void, callbacks: ProxyPluginCallbacks),
    /// `level`: 0=INFO, 1=WARN, 2=ERROR
    pub log_message: extern "C" fn(ctx: *const c_void, level: u8, msg: *const u8, msg_len: usize),
}

// SAFETY: Host API holds static function pointers and an opaque Box<PluginContext> pointer.
unsafe impl Send for ProxyPluginHostApi {}
unsafe impl Sync for ProxyPluginHostApi {}

unsafe fn str_from_raw<'a>(ptr: *const u8, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).unwrap_or("")
}

extern "C" fn host_get_data_folder(ctx: *const c_void, out_buf: *mut u8, out_cap: usize) -> usize {
    if ctx.is_null() || out_buf.is_null() || out_cap == 0 {
        return 0;
    }
    let ctx = unsafe { &*(ctx.cast::<PluginContext>()) };
    let folder = ctx.data_folder();
    let s = folder.to_string_lossy();
    let bytes = s.as_bytes();
    let n = bytes.len().min(out_cap);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, n);
    }
    n
}

extern "C" fn host_log_message(ctx: *const c_void, level: u8, msg: *const u8, msg_len: usize) {
    let text = unsafe { str_from_raw(msg, msg_len) };
    let plugin_name = if ctx.is_null() {
        "Plugin"
    } else {
        let ctx = unsafe { &*(ctx.cast::<PluginContext>()) };
        ctx.plugin_name()
    };
    match level {
        1 => tracing::warn!("[{plugin_name}] {text}"),
        2 => tracing::error!("[{plugin_name}] {text}"),
        _ => tracing::info!("[{plugin_name}] {text}"),
    }
}

extern "C" fn host_pre_login_cancel(ev: *mut c_void, reason: *const u8, reason_len: usize) {
    if ev.is_null() {
        return;
    }
    let ev = unsafe { &mut *(ev.cast::<PreLoginEvent>()) };
    let msg = unsafe { str_from_raw(reason, reason_len) };
    ev.cancel(msg);
}

extern "C" fn host_pre_login_add_property(
    ev: *mut c_void,
    name: *const u8,
    name_len: usize,
    value: *const u8,
    value_len: usize,
) {
    if ev.is_null() {
        return;
    }
    let ev = unsafe { &mut *(ev.cast::<PreLoginEvent>()) };
    let k = unsafe { str_from_raw(name, name_len) }.to_string();
    let v = unsafe { str_from_raw(value, value_len) }.to_string();
    ev.forwarding_properties.push((k, v, None));
}

extern "C" fn host_pre_connect_set_target(ev: *mut c_void, target: *const u8, target_len: usize) {
    if ev.is_null() {
        return;
    }
    let ev = unsafe { &mut *(ev.cast::<ServerPreConnectEvent>()) };
    ev.target_server = unsafe { str_from_raw(target, target_len) }.to_string();
}

extern "C" fn host_register_callbacks(ctx: *const c_void, callbacks: ProxyPluginCallbacks) {
    if ctx.is_null() {
        return;
    }
    let ctx = unsafe { &*(ctx.cast::<PluginContext>()) };

    if let Some(cb) = callbacks.on_pre_login {
        ctx.on_pre_login(EventPriority::Normal, move |ev| {
            let username = ev.username.clone();
            let uuid = ev.uuid.to_string();
            let ip = ev.peer_ip.to_string();
            let protocol = ev.protocol_version;
            let ev_ptr = std::ptr::from_mut(ev).cast::<c_void>();
            cb(
                ev_ptr,
                username.as_ptr(),
                username.len(),
                uuid.as_ptr(),
                uuid.len(),
                ip.as_ptr(),
                ip.len(),
                protocol,
            );
        });
    }

    if let Some(cb) = callbacks.on_server_pre_connect {
        ctx.on_server_pre_connect(EventPriority::Normal, move |ev| {
            let username = ev.username.clone();
            let target = ev.target_server.clone();
            let ev_ptr = std::ptr::from_mut(ev).cast::<c_void>();
            cb(
                ev_ptr,
                username.as_ptr(),
                username.len(),
                target.as_ptr(),
                target.len(),
            );
        });
    }

    if let Some(cb) = callbacks.on_player_disconnect {
        ctx.on_player_disconnect(EventPriority::Normal, move |ev| {
            cb(ev.username.as_ptr(), ev.username.len());
        });
    }

    if let Some(cb) = callbacks.on_console_command {
        ctx.on_console_command(move |cmd| cb(cmd.as_ptr(), cmd.len()) != 0);
    }
}

type NativeCAbiInitFn = extern "C" fn(ProxyPluginHostApi) -> i32;
type NativeOnLoadFn = extern "C" fn(&PluginContext) -> i32;
type NativeOnUnloadFn = extern "C" fn();

struct NativeCAbiPluginBridge {
    init_fn: NativeCAbiInitFn,
    unload_fn: Option<NativeOnUnloadFn>,
}

unsafe impl Send for NativeCAbiPluginBridge {}
unsafe impl Sync for NativeCAbiPluginBridge {}

impl ProxyPlugin for NativeCAbiPluginBridge {
    fn on_load(&self, ctx: &PluginContext) -> Result<(), String> {
        let ctx_ptr = Box::into_raw(Box::new(ctx.clone())).cast::<c_void>();
        let api = ProxyPluginHostApi {
            ctx: ctx_ptr,
            get_data_folder: host_get_data_folder,
            pre_login_cancel: host_pre_login_cancel,
            pre_login_add_property: host_pre_login_add_property,
            pre_connect_set_target: host_pre_connect_set_target,
            register_callbacks: host_register_callbacks,
            log_message: host_log_message,
        };
        let code = (self.init_fn)(api);
        if code == 0 {
            Ok(())
        } else {
            Err(format!(
                "Native C-ABI proxy plugin proxy_plugin_init returned error code {code}"
            ))
        }
    }

    fn on_unload(&self) {
        if let Some(f) = self.unload_fn {
            f();
        }
    }
}

struct NativePluginBridge {
    on_load_fn: NativeOnLoadFn,
    on_unload_fn: Option<NativeOnUnloadFn>,
}

// SAFETY: Function pointers exported by a loaded dynamic library are thread-safe to store & invoke.
unsafe impl Send for NativePluginBridge {}
unsafe impl Sync for NativePluginBridge {}

impl ProxyPlugin for NativePluginBridge {
    fn on_load(&self, ctx: &PluginContext) -> Result<(), String> {
        let code = (self.on_load_fn)(ctx);
        if code == 0 {
            Ok(())
        } else {
            Err(format!("Native plugin on_load returned error code {code}"))
        }
    }

    fn on_unload(&self) {
        if let Some(f) = self.on_unload_fn {
            f();
        }
    }
}

/// Loads native Rust/C-ABI dynamic library plugins (`.dll` on Windows, `.so` on Linux, `.dylib` on macOS).
///
/// Preferred pure C-ABI exports (crash-free across allocators):
/// - `VULTRITE_PROXY_API_VERSION: u32 = PLUGIN_API_VERSION`
/// - `PROXY_METADATA: NativePluginMetadata` (or `METADATA`)
/// - `extern "C" fn proxy_plugin_init(host: ProxyPluginHostApi) -> i32`
/// - Optional: `extern "C" fn plugin_on_unload()`
pub struct NativePluginLoader;

impl PluginLoader for NativePluginLoader {
    fn can_load(&self, path: &Path) -> bool {
        let ext = path.extension().unwrap_or_default();
        if cfg!(target_os = "windows") {
            ext.eq_ignore_ascii_case("dll")
        } else if cfg!(target_os = "macos") {
            ext.eq_ignore_ascii_case("dylib")
        } else {
            ext.eq_ignore_ascii_case("so")
        }
    }

    fn load(
        &self,
        path: &Path,
    ) -> Result<(Arc<dyn ProxyPlugin>, PluginMetadata, Box<dyn Any + Send + Sync>), LoaderError> {
        // SAFETY: Dynamic library explicitly placed by the server administrator in `plugins/`.
        let library = unsafe { Library::new(path) }
            .map_err(|e| LoaderError::LibraryLoad(e.to_string()))?;

        // 1. Validate `VULTRITE_PROXY_API_VERSION`
        let api_version = unsafe {
            let sym = library
                .get::<*const u32>(b"VULTRITE_PROXY_API_VERSION\0")
                .map_err(|_| LoaderError::ApiVersionMissing)?;
            **sym
        };
        if api_version != PLUGIN_API_VERSION {
            return Err(LoaderError::ApiVersionMismatch {
                plugin_version: api_version,
                proxy_version: PLUGIN_API_VERSION,
            });
        }

        // 2. Read ABI-safe `PROXY_METADATA` (for universal Proxy+Server plugins) or `METADATA`
        let metadata: PluginMetadata = unsafe {
            let sym = library
                .get::<*const NativePluginMetadata>(b"PROXY_METADATA\0")
                .or_else(|_| library.get::<*const NativePluginMetadata>(b"METADATA\0"))
                .map_err(|_| LoaderError::MetadataMissing)?;
            (**sym).into()
        };

        let unload_fn: Option<NativeOnUnloadFn> = unsafe {
            library
                .get::<NativeOnUnloadFn>(b"plugin_on_unload\0")
                .ok()
                .map(|s| *s)
        };

        // 3. Prefer pure C-ABI `proxy_plugin_init` (zero cross-allocator heap corruption!)
        let c_abi_init: Option<NativeCAbiInitFn> = unsafe {
            library
                .get::<NativeCAbiInitFn>(b"proxy_plugin_init\0")
                .ok()
                .map(|s| *s)
        };
        if let Some(init_fn) = c_abi_init {
            let plugin: Arc<dyn ProxyPlugin> = Arc::new(NativeCAbiPluginBridge {
                init_fn,
                unload_fn,
            });
            return Ok((plugin, metadata, Box::new(library) as Box<dyn Any + Send + Sync>));
        }

        // 4. Legacy fallback: `plugin_on_load`
        let on_load_fn: NativeOnLoadFn = unsafe {
            let sym = library
                .get::<NativeOnLoadFn>(b"plugin_on_load\0")
                .map_err(|_| LoaderError::EntrypointMissing)?;
            *sym
        };

        let plugin: Arc<dyn ProxyPlugin> = Arc::new(NativePluginBridge {
            on_load_fn,
            on_unload_fn: unload_fn,
        });

        Ok((plugin, metadata, Box::new(library) as Box<dyn Any + Send + Sync>))
    }

    fn runtime_name(&self) -> &'static str {
        "native"
    }
}
