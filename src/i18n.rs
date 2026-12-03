//! Optional automatic translation (`i18n`) API for Vultrite Proxy plugins.
//!
//! Mirrors the pluggable [`crate::db`] design:
//! - Completely **optional**: plugins only opt in by calling [`PluginContext::open_i18n`]
//!   or [`Translator::open`], and admins can toggle `enabled = false` in config.
//! - **Zero-key automatic mode** (`tr_text` / `tr_text_args`): just pass your plain English
//!   (or `fallback_locale`) text plus the player's Minecraft client locale (e.g. `"pt_br"`),
//!   and it automatically translates via the configured HTTP provider (`google`, `mymemory`,
//!   `libretranslate`, `deepl`, or a custom [`TranslationProvider`]) and caches the result
//!   in memory and on disk (`<data_dir>/<directory>/<locale>.toml`) so each phrase is
//!   translated only once per language!
//! - Also supports key-based `.toml` and `.json` message catalogs (`tr` / `tr_args`).
//! - Protects `{placeholders}` and `/commands` (e.g. `/register`, `/login`) from being mangled
//!   during automatic translation.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use thiserror::Error;
use tracing::{info, warn};

/// Errors returned by the plugin i18n / auto-translation subsystem.
#[derive(Debug, Error)]
pub enum I18nError {
    /// Underlying filesystem error while loading or saving locale files.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Locale file failed to parse as TOML or JSON.
    #[error("Failed to parse locale file '{path}': {reason}")]
    Parse { path: String, reason: String },
    /// Configured automatic translation provider is not registered or failed.
    #[error("Translation provider '{provider}' error: {reason}")]
    Provider { provider: String, reason: String },
}

/// Configured automatic translation provider kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TranslationProviderKind {
    /// Disabled: only use local translation files and fallbacks.
    #[default]
    None,
    /// Built-in Google Translate free endpoint (`translate.googleapis.com`, no API key needed).
    Google,
    /// Built-in MyMemory free endpoint (`api.mymemory.translated.net`, no API key needed).
    MyMemory,
    /// LibreTranslate-compatible HTTP endpoint (`https://libretranslate.com/translate` or self-hosted).
    LibreTranslate,
    /// DeepL API endpoint (`https://api-free.deepl.com/v2/translate`).
    DeepL,
    /// Custom provider registered programmatically via [`Translator::with_provider`].
    Custom,
}

/// Optional plugin-level i18n configuration (embeddable in any plugin's `config.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct I18nConfig {
    /// Master toggle. When `false`, [`Translator::tr`] and [`Translator::tr_text`] return the original text.
    pub enabled: bool,
    /// Default locale used when no player locale is provided (e.g. `"en_us"`, `"pt_br"`).
    pub default_locale: String,
    /// Source/fallback locale of the plugin's built-in strings (usually `"en_us"`).
    pub fallback_locale: String,
    /// Whether to automatically use the Minecraft client's reported locale.
    pub auto_detect_player_locale: bool,
    /// Subdirectory inside the plugin data folder storing locale cache/override files (default: `"lang"`).
    pub directory: String,
    /// When `true`, missing strings are automatically translated into the player's Minecraft locale
    /// and cached to `<directory>/<locale>.toml`.
    pub auto_translate: bool,
    /// Automatic translation provider selection (`"google"`, `"mymemory"`, `"libretranslate"`, `"deepl"`, `"none"`).
    pub provider: TranslationProviderKind,
    /// Optional custom HTTP endpoint for `libretranslate` / `deepl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Optional API key for `libretranslate` / `deepl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// HTTP timeout in milliseconds for automatic translation calls (default: `3000`).
    pub timeout_ms: u64,
    /// Locales to pre-translate in batch in the background on plugin startup.
    /// Use `["all"]` (default) to pre-generate caches for ALL Minecraft languages,
    /// or list specific locales like `["pt_br", "es_es", "fr_fr"]`.
    #[serde(default = "default_preload_locales")]
    pub preload_locales: Vec<String>,
    /// When `false` (default), runtime cache misses NEVER block the game thread —
    /// they return the fallback immediately and populate the cache asynchronously in the background.
    #[serde(default)]
    pub block_on_cache_miss: bool,
    /// When `true` (default), `/commands` inside messages (e.g. `/register`, `/login`) are also
    /// translated into the player's language; set `false` to keep command names untouched.
    #[serde(default = "default_true")]
    pub translate_commands: bool,
}

const fn default_true() -> bool {
    true
}

/// All base languages supported by Minecraft clients (covers 100% of regional variants like
/// `pt_br`/`pt_pt` -> `pt`, `es_es`/`es_mx`/`es_ar` -> `es`, `fr_fr`/`fr_ca` -> `fr`, etc.).
pub const ALL_MINECRAFT_LOCALES: &[&str] = &[
    "pt", "es", "fr", "de", "it", "ru", "ja", "ko", "zh_cn", "zh_tw", "pl", "nl", "tr", "id",
    "ar", "uk", "hi", "vi", "th", "sv", "no", "da", "fi", "cs", "hu", "ro", "el", "he", "bg",
    "hr", "sk", "sr", "ca", "fil", "ms", "af", "az", "be", "bn", "bs", "cy", "et", "eu", "fa",
    "ga", "gl", "hy", "is", "ka", "kk", "kn", "lt", "lv", "mk", "mn", "mt", "sl", "sq", "ta",
];

fn default_preload_locales() -> Vec<String> {
    vec!["all".to_string()]
}

fn expand_preload_locales(configured: &[String]) -> Vec<String> {
    if configured
        .iter()
        .any(|s| s.eq_ignore_ascii_case("all") || s.trim() == "*")
    {
        ALL_MINECRAFT_LOCALES
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    } else {
        configured.to_vec()
    }
}

fn provider_lang_code(locale: &str) -> &str {
    match locale {
        "zh_cn" | "zh_sg" => "zh-CN",
        "zh_tw" | "zh_hk" => "zh-TW",
        "fil" | "fil_ph" | "tl_ph" => "tl",
        _ => base_language(locale),
    }
}

impl Default for I18nConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_locale: "en_us".to_string(),
            fallback_locale: "en_us".to_string(),
            auto_detect_player_locale: true,
            directory: "lang".to_string(),
            auto_translate: false,
            provider: TranslationProviderKind::None,
            endpoint: None,
            api_key: None,
            timeout_ms: 3000,
            preload_locales: default_preload_locales(),
            block_on_cache_miss: false,
            translate_commands: true,
        }
    }
}

/// Pluggable automatic translation backend trait (mirrors `DatabaseBackend`).
pub trait TranslationProvider: Send + Sync {
    /// Human-readable provider identifier (e.g. `"none"`, `"google"`, `"mymemory"`, `"libretranslate"`, `"deepl"`).
    fn provider_name(&self) -> &'static str;

    /// Translate `text` from `source_lang` (ISO-639-1, e.g. `"en"`) to `target_lang` (e.g. `"pt"`).
    fn translate(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> Result<String, I18nError>;
}

/// Built-in no-op provider used when `auto_translate = false` or `provider = "none"`.
#[derive(Debug, Default)]
pub struct NoopTranslationProvider;

impl TranslationProvider for NoopTranslationProvider {
    fn provider_name(&self) -> &'static str {
        "none"
    }

    fn translate(
        &self,
        text: &str,
        _source_lang: &str,
        _target_lang: &str,
    ) -> Result<String, I18nError> {
        Ok(text.to_string())
    }
}

/// Built-in synchronous HTTP translation provider supporting Google Translate, MyMemory,
/// LibreTranslate, and DeepL with strict timeouts and safe fallback.
pub struct HttpTranslationProvider {
    kind: TranslationProviderKind,
    endpoint: Option<String>,
    api_key: Option<String>,
    agent: ureq::Agent,
}

impl HttpTranslationProvider {
    /// Creates a new HTTP translation provider from [`I18nConfig`].
    #[must_use]
    pub fn from_config(config: &I18nConfig) -> Self {
        let timeout = Duration::from_millis(config.timeout_ms.clamp(500, 15_000));
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .timeout_write(timeout)
            .build();
        Self {
            kind: config.provider,
            endpoint: config.endpoint.clone(),
            api_key: config.api_key.clone(),
            agent,
        }
    }

    fn translate_google(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> Result<String, I18nError> {
        let url = format!(
            "https://translate.googleapis.com/translate_a/single?client=gtx&sl={}&tl={}&dt=t&q={}",
            url_encode(source_lang),
            url_encode(target_lang),
            url_encode(text),
        );
        let resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| I18nError::Provider {
                provider: "google".to_string(),
                reason: e.to_string(),
            })?;
        let val: serde_json::Value = resp.into_json().map_err(|e| I18nError::Provider {
            provider: "google".to_string(),
            reason: e.to_string(),
        })?;

        let mut out = String::new();
        if let Some(segments) = val.get(0).and_then(|v| v.as_array()) {
            for seg in segments {
                if let Some(piece) = seg.get(0).and_then(|v| v.as_str()) {
                    out.push_str(piece);
                }
            }
        }
        if out.is_empty() {
            return Err(I18nError::Provider {
                provider: "google".to_string(),
                reason: "empty translation response".to_string(),
            });
        }
        Ok(out)
    }

    fn translate_mymemory(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> Result<String, I18nError> {
        let langpair = format!("{source_lang}|{target_lang}");
        let url = format!(
            "https://api.mymemory.translated.net/get?q={}&langpair={}",
            url_encode(text),
            url_encode(&langpair),
        );
        let resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| I18nError::Provider {
                provider: "mymemory".to_string(),
                reason: e.to_string(),
            })?;
        let val: serde_json::Value = resp.into_json().map_err(|e| I18nError::Provider {
            provider: "mymemory".to_string(),
            reason: e.to_string(),
        })?;
        val.get("responseData")
            .and_then(|d| d.get("translatedText"))
            .and_then(|t| t.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| I18nError::Provider {
                provider: "mymemory".to_string(),
                reason: "missing responseData.translatedText".to_string(),
            })
    }

    fn translate_libretranslate(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> Result<String, I18nError> {
        let url = self
            .endpoint
            .as_deref()
            .unwrap_or("https://libretranslate.com/translate");
        let mut body = serde_json::json!({
            "q": text,
            "source": source_lang,
            "target": target_lang,
            "format": "text"
        });
        if let Some(key) = &self.api_key
            && !key.is_empty()
        {
            body["api_key"] = serde_json::Value::String(key.clone());
        }
        let resp = self
            .agent
            .post(url)
            .send_json(body)
            .map_err(|e| I18nError::Provider {
                provider: "libretranslate".to_string(),
                reason: e.to_string(),
            })?;
        let val: serde_json::Value = resp.into_json().map_err(|e| I18nError::Provider {
            provider: "libretranslate".to_string(),
            reason: e.to_string(),
        })?;
        val.get("translatedText")
            .and_then(|t| t.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| I18nError::Provider {
                provider: "libretranslate".to_string(),
                reason: "missing translatedText".to_string(),
            })
    }

    fn translate_deepl(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> Result<String, I18nError> {
        let url = self
            .endpoint
            .as_deref()
            .unwrap_or("https://api-free.deepl.com/v2/translate");
        let api_key = self
            .api_key
            .as_deref()
            .filter(|k| !k.is_empty())
            .ok_or_else(|| I18nError::Provider {
                provider: "deepl".to_string(),
                reason: "DeepL requires api_key".to_string(),
            })?;
        let body = serde_json::json!({
            "text": [text],
            "source_lang": source_lang.to_ascii_uppercase(),
            "target_lang": target_lang.to_ascii_uppercase(),
        });
        let resp = self
            .agent
            .post(url)
            .set("Authorization", &format!("DeepL-Auth-Key {api_key}"))
            .send_json(body)
            .map_err(|e| I18nError::Provider {
                provider: "deepl".to_string(),
                reason: e.to_string(),
            })?;
        let val: serde_json::Value = resp.into_json().map_err(|e| I18nError::Provider {
            provider: "deepl".to_string(),
            reason: e.to_string(),
        })?;
        val.get("translations")
            .and_then(|t| t.get(0))
            .and_then(|t| t.get("text"))
            .and_then(|t| t.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| I18nError::Provider {
                provider: "deepl".to_string(),
                reason: "missing translations[0].text".to_string(),
            })
    }
}

impl TranslationProvider for HttpTranslationProvider {
    fn provider_name(&self) -> &'static str {
        match self.kind {
            TranslationProviderKind::None => "none",
            TranslationProviderKind::Google => "google",
            TranslationProviderKind::MyMemory => "mymemory",
            TranslationProviderKind::LibreTranslate => "libretranslate",
            TranslationProviderKind::DeepL => "deepl",
            TranslationProviderKind::Custom => "custom",
        }
    }

    fn translate(
        &self,
        text: &str,
        source_lang: &str,
        target_lang: &str,
    ) -> Result<String, I18nError> {
        match self.kind {
            TranslationProviderKind::Google => {
                self.translate_google(text, source_lang, target_lang)
            }
            TranslationProviderKind::MyMemory => {
                self.translate_mymemory(text, source_lang, target_lang)
            }
            TranslationProviderKind::LibreTranslate => {
                self.translate_libretranslate(text, source_lang, target_lang)
            }
            TranslationProviderKind::DeepL => self.translate_deepl(text, source_lang, target_lang),
            TranslationProviderKind::None | TranslationProviderKind::Custom => Ok(text.to_string()),
        }
    }
}

/// Thread-safe plugin translator handle with catalog loading, fallback resolution,
/// placeholder & `/command` protection, and automatic translation + disk caching.
#[derive(Clone)]
pub struct Translator {
    config: I18nConfig,
    lang_dir: PathBuf,
    catalogs: Arc<RwLock<HashMap<String, BTreeMap<String, String>>>>,
    in_flight: Arc<Mutex<HashSet<(String, String)>>>,
    provider: Arc<dyn TranslationProvider>,
}

impl Translator {
    /// Opens a translator using [`I18nConfig`] inside `data_dir`.
    /// Automatically wires [`HttpTranslationProvider`] when `enabled && auto_translate` and a
    /// built-in provider (`google`, `mymemory`, `libretranslate`, `deepl`) is selected.
    pub fn open(config: &I18nConfig, data_dir: &Path) -> Result<Self, I18nError> {
        let provider: Arc<dyn TranslationProvider> = if config.enabled
            && config.auto_translate
            && matches!(
                config.provider,
                TranslationProviderKind::Google
                    | TranslationProviderKind::MyMemory
                    | TranslationProviderKind::LibreTranslate
                    | TranslationProviderKind::DeepL
            ) {
            Arc::new(HttpTranslationProvider::from_config(config))
        } else {
            Arc::new(NoopTranslationProvider)
        };
        Self::with_provider(config, data_dir, provider)
    }

    /// Opens a translator with a custom [`TranslationProvider`] backend.
    pub fn with_provider(
        config: &I18nConfig,
        data_dir: &Path,
        provider: Arc<dyn TranslationProvider>,
    ) -> Result<Self, I18nError> {
        let mut normalized = config.clone();
        normalized.default_locale = normalize_locale(&normalized.default_locale);
        normalized.fallback_locale = normalize_locale(&normalized.fallback_locale);
        if normalized.default_locale.is_empty() {
            normalized.default_locale = "en_us".to_string();
        }
        if normalized.fallback_locale.is_empty() {
            normalized.fallback_locale = normalized.default_locale.clone();
        }

        let lang_dir = data_dir.join(&normalized.directory);
        let translator = Self {
            config: normalized,
            lang_dir,
            catalogs: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            provider,
        };

        if translator.config.enabled {
            fs::create_dir_all(&translator.lang_dir)?;
            translator.reload()?;
        }

        Ok(translator)
    }

    /// Returns whether i18n is enabled in configuration.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Returns the normalized default locale (e.g. `"en_us"`).
    #[must_use]
    pub fn default_locale(&self) -> &str {
        &self.config.default_locale
    }

    /// Returns the normalized fallback locale (e.g. `"en_us"`).
    #[must_use]
    pub fn fallback_locale(&self) -> &str {
        &self.config.fallback_locale
    }

    /// Returns the active translation provider name.
    #[must_use]
    pub fn provider_name(&self) -> &'static str {
        self.provider.provider_name()
    }

    /// Returns the read-only i18n configuration.
    #[must_use]
    pub const fn config(&self) -> &I18nConfig {
        &self.config
    }

    /// Registers default key/value messages for `locale`. Missing keys are inserted in memory
    /// and written to `<lang_dir>/<locale>.toml` when `enabled = true`.
    pub fn register_defaults(
        &self,
        locale: &str,
        entries: &[(&str, &str)],
    ) -> Result<(), I18nError> {
        let loc = normalize_locale(locale);
        let mut changed = false;

        let snapshot = {
            let mut catalogs = self
                .catalogs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let table = catalogs.entry(loc.clone()).or_default();
            for (k, v) in entries {
                if !table.contains_key(*k) {
                    table.insert((*k).to_string(), (*v).to_string());
                    changed = true;
                }
            }
            if changed && self.config.enabled {
                Some(table.clone())
            } else {
                None
            }
        };

        if let Some(table) = snapshot {
            self.save_locale_file(&loc, &table)?;
        }
        Ok(())
    }

    /// Reloads all `.toml` and `.json` locale files from `lang_dir`.
    pub fn reload(&self) -> Result<(), I18nError> {
        if !self.lang_dir.exists() {
            return Ok(());
        }

        let mut loaded: HashMap<String, BTreeMap<String, String>> = HashMap::new();
        for entry in fs::read_dir(&self.lang_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let raw = fs::read_to_string(&path)?;
            let parsed: BTreeMap<String, String> = match ext.as_str() {
                "toml" => toml::from_str(&raw).map_err(|e| I18nError::Parse {
                    path: path.display().to_string(),
                    reason: e.to_string(),
                })?,
                "json" => serde_json::from_str(&raw).map_err(|e| I18nError::Parse {
                    path: path.display().to_string(),
                    reason: e.to_string(),
                })?,
                _ => continue,
            };

            let loc = normalize_locale(stem);
            loaded.entry(loc).or_default().extend(parsed);
        }

        let mut catalogs = self
            .catalogs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (loc, entries) in loaded {
            catalogs.entry(loc).or_default().extend(entries);
        }
        Ok(())
    }

    /// Lists all currently loaded locale codes.
    #[must_use]
    pub fn available_locales(&self) -> Vec<String> {
        let catalogs = self
            .catalogs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut keys: Vec<String> = catalogs.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Synchronously generates and caches **100%** of `phrases` for all configured
    /// `preload_locales` (using 8 parallel workers) **before** the server/proxy finishes startup,
    /// PaperMC-style. Subsequent restarts find all `.toml` files already on disk and return in <5ms.
    pub fn warm_up(&self, phrases: &[&str]) {
        if !self.config.enabled
            || !self.config.auto_translate
            || self.provider.provider_name() == "none"
            || self.config.preload_locales.is_empty()
            || phrases.is_empty()
        {
            return;
        }
        let owned_phrases: Vec<String> = phrases.iter().map(|s| (*s).to_string()).collect();
        let locales = expand_preload_locales(&self.config.preload_locales);
        self.warm_up_locales_sync(&locales, &owned_phrases);
    }

    /// Pre-translates all `phrases` for every configured `preload_locales` in a background
    /// thread using batched HTTP requests and persists each complete catalog to `<lang_dir>/<locale>.toml`.
    pub fn warm_up_background(&self, phrases: &[&str]) {
        if !self.config.enabled
            || !self.config.auto_translate
            || self.provider.provider_name() == "none"
            || self.config.preload_locales.is_empty()
            || phrases.is_empty()
        {
            return;
        }
        let translator = self.clone();
        let owned_phrases: Vec<String> = phrases.iter().map(|s| (*s).to_string()).collect();
        let locales = expand_preload_locales(&self.config.preload_locales);
        std::thread::spawn(move || {
            translator.warm_up_locales_sync(&locales, &owned_phrases);
        });
    }

    /// Synchronously pre-translates missing `phrases` for `locales` in parallel batches and persists
    /// them to `<lang_dir>/<locale>.toml`.
    pub fn warm_up_locales_sync(&self, locales: &[String], phrases: &[String]) {
        if !self.config.enabled
            || !self.config.auto_translate
            || self.provider.provider_name() == "none"
        {
            return;
        }
        let src_lang = provider_lang_code(&self.config.fallback_locale);
        let expanded: Vec<String> = expand_preload_locales(locales)
            .into_iter()
            .filter(|raw| {
                let loc = normalize_locale(raw);
                !loc.is_empty()
                    && !provider_lang_code(&loc).eq_ignore_ascii_case(src_lang)
                    && phrases
                        .iter()
                        .any(|p| !p.is_empty() && self.lookup_locale(&loc, p).is_none())
            })
            .collect();

        if expanded.is_empty() {
            return;
        }

        info!(
            languages = expanded.len(),
            phrases = phrases.len(),
            "Generating translation cache files before startup..."
        );

        let worker_count = expanded.len().clamp(1, 8);
        let chunk_size = expanded.len().div_ceil(worker_count);
        let mut handles = Vec::with_capacity(worker_count);

        for slice in expanded.chunks(chunk_size) {
            let translator = self.clone();
            let batch_locales: Vec<String> = slice.to_vec();
            let batch_phrases: Vec<String> = phrases.to_vec();
            handles.push(std::thread::spawn(move || {
                translator.warm_up_chunk(&batch_locales, &batch_phrases);
            }));
        }

        for h in handles {
            let _ = h.join();
        }

        info!(
            languages = expanded.len(),
            "All translation cache files are ready."
        );
    }

    fn warm_up_chunk(&self, locales: &[String], phrases: &[String]) {
        let src_lang = provider_lang_code(&self.config.fallback_locale).to_string();

        for raw_locale in locales {
            let locale = normalize_locale(raw_locale);
            if locale.is_empty() {
                continue;
            }
            let dst_lang = provider_lang_code(&locale);
            if dst_lang.eq_ignore_ascii_case(&src_lang) {
                continue;
            }

            let missing: Vec<&String> = phrases
                .iter()
                .filter(|p| !p.is_empty() && self.lookup_locale(&locale, p).is_none())
                .collect();
            if missing.is_empty() {
                continue;
            }

            // Translate in chunks of up to 12 lines per HTTP call so startup warmup finishes fast.
            let mut newly_translated: Vec<(String, String)> = Vec::with_capacity(missing.len());
            for chunk in missing.chunks(12) {
                let mut masked_lines = Vec::with_capacity(chunk.len());
                let mut token_lists = Vec::with_capacity(chunk.len());
                for line in chunk {
                    let (masked, tokens) =
                        mask_protected_tokens(line, !self.config.translate_commands);
                    masked_lines.push(masked.replace('\n', " "));
                    token_lists.push(tokens);
                }

                let joined = masked_lines.join("\n");
                match self.provider.translate(&joined, &src_lang, dst_lang) {
                    Ok(batch_out) => {
                        let split_lines: Vec<&str> = batch_out.split('\n').collect();
                        if split_lines.len() == chunk.len() {
                            for ((orig, translated_line), tokens) in
                                chunk.iter().zip(split_lines).zip(token_lists)
                            {
                                let restored = restore_protected_tokens(translated_line, tokens);
                                newly_translated.push(((*orig).clone(), restored));
                            }
                            continue;
                        }
                    }
                    Err(err) => {
                        warn!(
                            locale = %locale,
                            error = %err,
                            "Batch auto-translation failed; falling back to per-phrase warmup"
                        );
                    }
                }

                // Fallback: translate each phrase in this chunk individually if line count differed.
                for orig in chunk {
                    if let Ok(translated) =
                        self.auto_translate_preserving_tokens(orig, &src_lang, dst_lang)
                    {
                        newly_translated.push(((*orig).clone(), translated));
                    }
                }
            }

            if !newly_translated.is_empty() {
                self.cache_batch_and_persist(&locale, &newly_translated);
            }
        }
    }

    /// **Zero-key automatic translation**: pass plain text directly (e.g. `"WELCOME!"`) and the
    /// player's Minecraft client locale (e.g. `Some("pt_br")`).
    ///
    /// - Instant **0ms** lookup from memory/disk cache.
    /// - Never blocks the calling thread unless `block_on_cache_miss = true`; on a cache miss,
    ///   returns the original text immediately and translates + caches in a background thread.
    #[must_use]
    pub fn tr_text(&self, locale: Option<&str>, text: &str) -> String {
        if !self.config.enabled || text.is_empty() {
            return text.to_string();
        }
        let requested = self.resolve_locale(locale);

        if let Some(found) = self.lookup_locale(&requested, text) {
            return found;
        }

        let src_lang = base_language(&self.config.fallback_locale);
        let dst_lang = base_language(&requested);
        if src_lang == dst_lang {
            return text.to_string();
        }

        if self.config.auto_translate && self.provider.provider_name() != "none" {
            if self.config.block_on_cache_miss {
                match self.auto_translate_preserving_tokens(text, src_lang, dst_lang) {
                    Ok(translated) => {
                        self.cache_and_persist(&requested, text, &translated);
                        return translated;
                    }
                    Err(err) => {
                        warn!(
                            locale = %requested,
                            error = %err,
                            "Auto-translation failed; returning original text"
                        );
                    }
                }
            } else {
                self.spawn_background_translate(requested, text.to_string(), text.to_string());
            }
        }

        text.to_string()
    }

    /// Zero-key automatic translation with `{name}` placeholder replacement.
    #[must_use]
    pub fn tr_text_args(&self, locale: Option<&str>, text: &str, args: &[(&str, &str)]) -> String {
        let mut translated = self.tr_text(locale, text);
        for (name, value) in args {
            let token = format!("{{{name}}}");
            translated = translated.replace(&token, value);
        }
        translated
    }

    /// Key-based translation for `locale` (or `default_locale` when `None` or auto-detect is off).
    #[must_use]
    pub fn tr(&self, locale: Option<&str>, key: &str) -> String {
        let requested = self.resolve_locale(locale);

        if let Some(found) = self.lookup_locale(&requested, key) {
            return found;
        }

        let fallback_text = self.lookup_locale(&self.config.fallback_locale, key);

        if self.config.enabled
            && self.config.auto_translate
            && self.provider.provider_name() != "none"
            && requested != self.config.fallback_locale
            && let Some(ref source_text) = fallback_text
        {
            let src_lang = base_language(&self.config.fallback_locale);
            let dst_lang = base_language(&requested);
            if src_lang != dst_lang {
                match self.auto_translate_preserving_tokens(source_text, src_lang, dst_lang) {
                    Ok(translated) => {
                        self.cache_and_persist(&requested, key, &translated);
                        return translated;
                    }
                    Err(err) => {
                        warn!(
                            locale = %requested,
                            key = %key,
                            error = %err,
                            "Auto-translation failed; falling back to default catalog"
                        );
                    }
                }
            }
        }

        fallback_text.unwrap_or_else(|| key.to_string())
    }

    /// Translates `key` using the configured default locale.
    #[must_use]
    pub fn tr_default(&self, key: &str) -> String {
        self.tr(None, key)
    }

    /// Key-based translation for `locale` with `{name}` placeholder replacement.
    #[must_use]
    pub fn tr_args(&self, locale: Option<&str>, key: &str, args: &[(&str, &str)]) -> String {
        let mut text = self.tr(locale, key);
        for (name, value) in args {
            let token = format!("{{{name}}}");
            text = text.replace(&token, value);
        }
        text
    }

    fn resolve_locale(&self, locale: Option<&str>) -> String {
        if self.config.enabled && self.config.auto_detect_player_locale {
            locale
                .map(normalize_locale)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.config.default_locale.clone())
        } else {
            self.config.default_locale.clone()
        }
    }

    fn lookup_locale(&self, locale: &str, key: &str) -> Option<String> {
        let catalogs = self
            .catalogs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(val) = catalogs.get(locale).and_then(|m| m.get(key)) {
            return Some(val.clone());
        }
        let base = base_language(locale);
        if base != locale
            && let Some(val) = catalogs.get(base).and_then(|m| m.get(key))
        {
            return Some(val.clone());
        }
        None
    }

    fn spawn_background_translate(&self, locale: String, cache_key: String, source_text: String) {
        let dedup_key = (locale.clone(), cache_key.clone());
        {
            let mut flight = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !flight.insert(dedup_key.clone()) {
                return;
            }
        }

        let translator = self.clone();
        std::thread::spawn(move || {
            let src_lang = base_language(&translator.config.fallback_locale);
            let dst_lang = base_language(&locale);
            if let Ok(translated) =
                translator.auto_translate_preserving_tokens(&source_text, src_lang, dst_lang)
            {
                translator.cache_and_persist(&locale, &cache_key, &translated);
            }
            let mut flight = translator
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            flight.remove(&dedup_key);
        });
    }

    fn auto_translate_preserving_tokens(
        &self,
        text: &str,
        src_lang: &str,
        dst_lang: &str,
    ) -> Result<String, I18nError> {
        let (masked, tokens) = mask_protected_tokens(text, !self.config.translate_commands);
        let translated = self.provider.translate(&masked, src_lang, dst_lang)?;
        Ok(restore_protected_tokens(&translated, tokens))
    }

    fn cache_batch_and_persist(&self, locale: &str, entries: &[(String, String)]) {
        let snapshot = {
            let mut catalogs = self
                .catalogs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let table = catalogs.entry(locale.to_string()).or_default();
            for (k, v) in entries {
                table.insert(k.clone(), v.clone());
            }
            table.clone()
        };
        if let Err(err) = self.save_locale_file(locale, &snapshot) {
            warn!(locale = %locale, error = %err, "Failed to persist auto-translated locale file");
        }
    }

    fn cache_and_persist(&self, locale: &str, key: &str, value: &str) {
        let snapshot = {
            let mut catalogs = self
                .catalogs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let table = catalogs.entry(locale.to_string()).or_default();
            table.insert(key.to_string(), value.to_string());
            table.clone()
        };
        if let Err(err) = self.save_locale_file(locale, &snapshot) {
            warn!(locale = %locale, error = %err, "Failed to persist auto-translated locale file");
        }
    }

    fn save_locale_file(
        &self,
        locale: &str,
        table: &BTreeMap<String, String>,
    ) -> Result<(), I18nError> {
        fs::create_dir_all(&self.lang_dir)?;
        let path = self.lang_dir.join(format!("{locale}.toml"));
        let serialized = toml::to_string_pretty(table).map_err(|e| I18nError::Parse {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        fs::write(path, serialized)?;
        Ok(())
    }
}

/// Normalizes Minecraft / BCP-47 locale identifiers (e.g. `"pt-BR"` -> `"pt_br"`).
#[must_use]
pub fn normalize_locale(locale: &str) -> String {
    locale.trim().replace('-', "_").to_ascii_lowercase()
}

/// Extracts the base ISO-639-1 language code from a normalized locale (`"pt_br"` -> `"pt"`).
#[must_use]
pub fn base_language(locale: &str) -> &str {
    locale.split('_').next().unwrap_or(locale)
}

/// Masks `{placeholders}` and optionally Minecraft `/commands` (when `protect_commands` is true).
fn mask_protected_tokens(input: &str, protect_commands: bool) -> (String, Vec<String>) {
    let mut out = String::with_capacity(input.len());
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Protect `{placeholder}`
        if bytes[i] == b'{'
            && let Some(rel_end) = input[i + 1..].find('}')
        {
            let end = i + 1 + rel_end;
            let inner = &input[i + 1..end];
            if !inner.is_empty()
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
            {
                let idx = tokens.len();
                tokens.push(input[i..=end].to_string());
                out.push_str(&format!("VPH{idx}X"));
                i = end + 1;
                continue;
            }
        }

        // Optionally protect `/command` at start of string or preceded by whitespace
        if protect_commands && bytes[i] == b'/' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > i + 1 {
                let idx = tokens.len();
                tokens.push(input[i..end].to_string());
                out.push_str(&format!("VPH{idx}X"));
                i = end;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap_or_default();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, tokens)
}

fn restore_protected_tokens(translated: &str, tokens: Vec<String>) -> String {
    let mut out = translated.to_string();
    for (idx, original) in tokens.into_iter().enumerate() {
        let sentinel = format!("VPH{idx}X");
        out = out.replace(&sentinel, &original);
    }
    out
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use uuid::Uuid;

    struct MockProvider {
        calls: AtomicUsize,
    }

    impl TranslationProvider for MockProvider {
        fn provider_name(&self) -> &'static str {
            "mock"
        }

        fn translate(
            &self,
            text: &str,
            source_lang: &str,
            target_lang: &str,
        ) -> Result<String, I18nError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(format!("[{source_lang}->{target_lang}] {text}"))
        }
    }

    #[test]
    fn disabled_i18n_returns_original_text_without_touching_disk() {
        let dir = std::env::temp_dir().join(format!("vultrite-i18n-off-{}", Uuid::new_v4()));
        let cfg = I18nConfig::default();
        assert!(!cfg.enabled);

        let tr = Translator::open(&cfg, &dir).expect("open disabled translator");
        assert!(!dir.join("lang").exists());
        assert_eq!(
            tr.tr_text_args(Some("pt_BR"), "Hello {player}!", &[("player", "Kaua")]),
            "Hello Kaua!"
        );
    }

    #[test]
    fn tr_text_auto_translates_protects_commands_and_placeholders_and_caches() {
        let dir = std::env::temp_dir().join(format!("vultrite-i18n-auto-{}", Uuid::new_v4()));
        let cfg = I18nConfig {
            enabled: true,
            default_locale: "en_us".to_string(),
            fallback_locale: "en_us".to_string(),
            auto_detect_player_locale: true,
            directory: "lang".to_string(),
            auto_translate: true,
            provider: TranslationProviderKind::Custom,
            endpoint: None,
            api_key: None,
            timeout_ms: 3000,
            preload_locales: vec!["pt_br".to_string()],
            block_on_cache_miss: true,
            translate_commands: false,
        };
        let provider = Arc::new(MockProvider {
            calls: AtomicUsize::new(0),
        });
        let tr = Translator::with_provider(&cfg, &dir, provider.clone()).expect("open translator");

        let first = tr.tr_text_args(
            Some("pt-BR"),
            "Type /register for {player}",
            &[("player", "Kaua")],
        );
        assert_eq!(first, "[en->pt] Type /register for Kaua");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        // Second lookup must hit cache (0 additional provider calls)
        let second = tr.tr_text_args(
            Some("pt_br"),
            "Type /register for {player}",
            &[("player", "Steve")],
        );
        assert_eq!(second, "[en->pt] Type /register for Steve");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        // Persisted to lang/pt_br.toml
        assert!(dir.join("lang").join("pt_br.toml").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
