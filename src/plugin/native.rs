use crate::plugin::{LoaderError, PLUGIN_API_VERSION, PluginContext, PluginLoader, PluginMetadata, ProxyPlugin};
use libloading::Library;
use std::any::Any;
use std::path::Path;
use std::sync::Arc;

/// ABI-safe static metadata exported by native `.dll`/`.so`/`.dylib` plugins (`METADATA` symbol).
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

type NativeOnLoadFn = extern "C" fn(&PluginContext) -> i32;
type NativeOnUnloadFn = extern "C" fn();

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
/// Native plugins export:
/// - `#[unsafe(no_mangle)] pub static VULTRITE_PROXY_API_VERSION: u32 = PLUGIN_API_VERSION;`
/// - `#[unsafe(no_mangle)] pub static METADATA: NativePluginMetadata = ...;`
/// - `#[unsafe(no_mangle)] pub extern "C" fn plugin_on_load(ctx: &PluginContext) -> i32`
/// - Optional: `#[unsafe(no_mangle)] pub extern "C" fn plugin_on_unload()`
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

        // 3. Resolve `plugin_on_load` and optional `plugin_on_unload`
        let on_load_fn: NativeOnLoadFn = unsafe {
            let sym = library
                .get::<NativeOnLoadFn>(b"plugin_on_load\0")
                .map_err(|_| LoaderError::EntrypointMissing)?;
            *sym
        };
        let on_unload_fn: Option<NativeOnUnloadFn> = unsafe {
            library
                .get::<NativeOnUnloadFn>(b"plugin_on_unload\0")
                .ok()
                .map(|s| *s)
        };

        let plugin: Arc<dyn ProxyPlugin> = Arc::new(NativePluginBridge {
            on_load_fn,
            on_unload_fn,
        });

        Ok((plugin, metadata, Box::new(library) as Box<dyn Any + Send + Sync>))
    }

    fn runtime_name(&self) -> &'static str {
        "native"
    }
}
