//! Interactive console and logger for Vultrite Proxy — matching Vultrite Server's
//! `rustyline` `$ ` prompt, TAB autocomplete, inline hints, `ExternalPrinter`, command history,
//! and clean `HH:MM:SS  INFO ...` output.

use crate::config::ProxyConfig;
use crate::plugin::PluginManager;
use crate::proxy::ProxyState;
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::FileHistory;
use rustyline::validate::Validator;
use rustyline::{Context as RlContext, Editor, ExternalPrinter, Helper};
use std::borrow::Cow;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{info, warn};
use tracing_subscriber::fmt::MakeWriter;

const ROOT_COMMANDS: &[&str] = &[
    "help",
    "plugins",
    "servers",
    "glist",
    "end",
    "stop",
    "vlogin",
    "unregister",
];

const VLOGIN_SUBCOMMANDS: &[&str] = &[
    "reload",
    "list",
    "stats",
    "info",
    "unregister",
    "changepassword",
];

/// TAB-completer & inline hinter for the Vultrite Proxy console (mirrors `VultriteCommandCompleter`).
pub struct ProxyCommandCompleter;

impl Completer for ProxyCommandCompleter {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &RlContext<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let prefix = &line[..pos];
        let trimmed = prefix.trim_start();
        let leading_ws = prefix.len() - trimmed.len();
        let has_slash = trimmed.starts_with('/');
        let without_slash = trimmed.strip_prefix('/').unwrap_or(trimmed);

        if !without_slash.contains(' ') {
            let start = leading_ws + usize::from(has_slash);
            let needle = without_slash.to_ascii_lowercase();
            let candidates = ROOT_COMMANDS
                .iter()
                .filter(|c| c.starts_with(&needle))
                .map(|c| Pair {
                    display: (*c).to_string(),
                    replacement: (*c).to_string(),
                })
                .collect();
            return Ok((start, candidates));
        }

        let parts: Vec<&str> = without_slash.split_whitespace().collect();
        let ends_with_space = prefix.ends_with(' ');

        if parts
            .first()
            .is_some_and(|p| p.eq_ignore_ascii_case("vlogin"))
            && ((parts.len() == 1 && ends_with_space) || (parts.len() == 2 && !ends_with_space))
        {
            let needle = if ends_with_space { "" } else { parts[1] }.to_ascii_lowercase();
            let start = if ends_with_space {
                pos
            } else {
                pos - parts[1].len()
            };
            let candidates = VLOGIN_SUBCOMMANDS
                .iter()
                .filter(|c| c.starts_with(&needle))
                .map(|c| Pair {
                    display: (*c).to_string(),
                    replacement: (*c).to_string(),
                })
                .collect();
            return Ok((start, candidates));
        }

        Ok((pos, Vec::new()))
    }
}

impl Hinter for ProxyCommandCompleter {
    type Hint = String;

    fn hint(&self, line: &str, pos: usize, ctx: &RlContext<'_>) -> Option<Self::Hint> {
        if pos < line.len() || line.trim().is_empty() {
            return None;
        }
        let (start, candidates) = self.complete(line, pos, ctx).ok()?;
        let first = candidates.first()?;
        let typed = &line[start..pos];
        first
            .replacement
            .strip_prefix(typed)
            .filter(|rest| !rest.is_empty())
            .map(ToString::to_string)
    }
}

impl Highlighter for ProxyCommandCompleter {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        Cow::Owned(format!("\x1b[90m{hint}\x1b[0m"))
    }
}

impl Validator for ProxyCommandCompleter {}
impl Helper for ProxyCommandCompleter {}

pub type ProxyEditor = Editor<ProxyCommandCompleter, FileHistory>;

#[derive(Clone)]
struct ConsoleMakeWriter {
    printer: Option<Arc<Mutex<Box<dyn ExternalPrinter + Send>>>>,
}

struct ConsoleLineWriter {
    printer: Option<Arc<Mutex<Box<dyn ExternalPrinter + Send>>>>,
    buf: Vec<u8>,
}

impl Write for ConsoleLineWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        if let Some(ref printer) = self.printer
            && let Ok(mut guard) = printer.lock()
            && guard.print(text.clone()).is_ok()
        {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(text.as_bytes())?;
        stdout.flush()
    }
}

impl Drop for ConsoleLineWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl<'a> MakeWriter<'a> for ConsoleMakeWriter {
    type Writer = ConsoleLineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        ConsoleLineWriter {
            printer: self.printer.clone(),
            buf: Vec::with_capacity(128),
        }
    }
}

/// Initializes the Vultrite Server-style logger (`HH:MM:SS  INFO ...`) and returns an optional
/// `rustyline` editor with TAB autocomplete when stdin is an interactive TTY.
pub fn init_logger_and_editor() -> Option<ProxyEditor> {
    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let (editor, printer) = if is_tty {
        let cfg = rustyline::Config::builder()
            .completion_type(rustyline::CompletionType::List)
            .build();
        match Editor::with_config(cfg) {
            Ok(mut rl) => {
                rl.set_helper(Some(ProxyCommandCompleter));
                let p = rl.create_external_printer().ok().map(|ep| {
                    Arc::new(Mutex::new(Box::new(ep) as Box<dyn ExternalPrinter + Send>))
                });
                (Some(rl), p)
            }
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };

    let timer_format = time::macros::format_description!("[hour]:[minute]:[second]");
    let offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let timer = tracing_subscriber::fmt::time::OffsetTime::new(offset, timer_format);

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_timer(timer)
        .with_target(false)
        .with_ansi(is_tty)
        .with_writer(ConsoleMakeWriter { printer })
        .init();

    editor
}

/// Spawns the console reader thread (using `rustyline` with `$ ` prompt + TAB autocomplete when TTY).
pub fn spawn_console_reader(editor: Option<ProxyEditor>) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("vultrite-proxy-console".to_string())
        .spawn(move || {
            if let Some(mut rl) = editor {
                loop {
                    match rl.readline("$ ") {
                        Ok(line) => {
                            let trimmed = line.trim().to_string();
                            if !trimmed.is_empty() {
                                let _ = rl.add_history_entry(trimmed.as_str());
                                if tx.send(trimmed).is_err() {
                                    break;
                                }
                            }
                        }
                        Err(ReadlineError::Interrupted) => {
                            info!("CTRL-C");
                            let _ = tx.send("stop".to_string());
                            break;
                        }
                        Err(ReadlineError::Eof) => {
                            info!("CTRL-D");
                            let _ = tx.send("stop".to_string());
                            break;
                        }
                        Err(_) => break,
                    }
                }
            } else {
                let stdin = io::stdin();
                let mut reader = stdin.lock();
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim().to_string();
                            if !trimmed.is_empty() && tx.send(trimmed).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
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
            info!(
                "  <plugin command>  - Forwarded to loaded proxy plugins (e.g. vlogin, unregister)"
            );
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
                info!(
                    "  - {name} -> Java: {} | Bedrock: {}",
                    addr.java().unwrap_or("disabled"),
                    addr.bedrock().unwrap_or("disabled")
                );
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
