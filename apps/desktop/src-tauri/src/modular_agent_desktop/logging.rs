//! Logging through a `tracing` subscriber: to stdout, to a file in the log
//! directory and to the log viewer of the webview. Records written with `log`
//! by the libraries arrive through the same subscriber.

use std::io::{self, IsTerminal as _};

use serde::Serialize;
use tauri::plugin::TauriPlugin;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tracing::{Level, Metadata};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// The event a log line is sent to the webview with.
const EMIT_LOG: &str = "ma:log";

/// The target of what the webview's console forwards.
const TARGET_WEBVIEW: &str = "webview";

/// Days of log files kept.
const MAX_LOG_FILES: usize = 7;

/// Without `RUST_LOG`: info from everything, and
/// - Log node records (`modular_agent::patch`), debug level included;
/// - the execution trace (`modular_agent::trace`) off: its errors are
///   already shown on the nodes, and the rest is for when a run is being
///   looked into (`RUST_LOG=info,modular_agent::trace=debug`);
/// - only errors from tao's event loop runner, which warns
///   "RedrawEventsCleared emitted without explicit MainEventsCleared" on
///   Windows for no reason: https://github.com/tauri-apps/tao/issues/872
fn default_filter() -> String {
    let own = if cfg!(debug_assertions) {
        "debug"
    } else {
        "info"
    };
    format!(
        "info,modular_agent_desktop_lib={own},modular_agent::patch=debug,\
         modular_agent::trace=off,\
         tao::platform_impl::platform::event_loop::runner=error"
    )
}

/// Installs the subscriber as a plugin, so that it is in place before the
/// plugins registered after it are set up.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    tauri::plugin::Builder::new("logging")
        .setup(|app, _api| {
            init(app);
            Ok(())
        })
        .build()
}

fn init<R: Runtime>(app: &AppHandle<R>) {
    let filter = match std::env::var("RUST_LOG") {
        Ok(directives) if !directives.is_empty() => EnvFilter::new(directives),
        _ => EnvFilter::new(default_filter()),
    };
    // A span is written when it closes, which is when everything recorded on
    // it is known.
    let stdout = tracing_subscriber::fmt::layer()
        .with_ansi(io::stdout().is_terminal())
        .with_span_events(FmtSpan::CLOSE);
    let file = log_file(app).map(|file| {
        tracing_subscriber::fmt::layer()
            .with_writer(file)
            .with_ansi(false)
            .with_span_events(FmtSpan::CLOSE)
    });
    // The viewer shows the time and the level of a line itself.
    let webview = tracing_subscriber::fmt::layer()
        .with_writer(WebviewWriter(app.clone()))
        .with_ansi(false)
        .without_time()
        .with_level(false)
        .with_span_events(FmtSpan::CLOSE);
    let installed = tracing_subscriber::registry()
        .with(filter)
        .with(stdout)
        .with(file)
        .with(webview)
        .try_init();
    if let Err(e) = installed {
        eprintln!("Failed to install the log subscriber: {e}");
    }
}

/// One file a day in the app's log directory, named after the app.
fn log_file<R: Runtime>(app: &AppHandle<R>) -> Option<RollingFileAppender> {
    let dir = match app.path().app_log_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("No log directory, so no log file: {e}");
            return None;
        }
    };
    let file = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(app.package_info().name.as_str())
        .filename_suffix("log")
        .max_log_files(MAX_LOG_FILES)
        .build(&dir);
    match file {
        Ok(file) => Some(file),
        Err(e) => {
            eprintln!("Failed to open a log file in {}: {e}", dir.display());
            None
        }
    }
}

#[derive(Clone, Serialize)]
struct LogLine<'a> {
    /// 1 (trace) to 5 (error): the numbering of the log viewer.
    level: u8,
    message: &'a str,
}

fn level_number(level: &Level) -> u8 {
    match *level {
        Level::TRACE => 1,
        Level::DEBUG => 2,
        Level::INFO => 3,
        Level::WARN => 4,
        Level::ERROR => 5,
    }
}

/// Sends each formatted line to the webview as an [`EMIT_LOG`] event.
struct WebviewWriter<R: Runtime>(AppHandle<R>);

struct WebviewLine<R: Runtime> {
    app: AppHandle<R>,
    level: u8,
}

impl<'a, R: Runtime> MakeWriter<'a> for WebviewWriter<R> {
    type Writer = WebviewLine<R>;

    fn make_writer(&'a self) -> Self::Writer {
        WebviewLine {
            app: self.0.clone(),
            level: level_number(&Level::INFO),
        }
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        WebviewLine {
            app: self.0.clone(),
            level: level_number(meta.level()),
        }
    }
}

impl<R: Runtime> io::Write for WebviewLine<R> {
    /// The fmt layer writes an event as one buffer, so one call is one line.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let message = String::from_utf8_lossy(buf);
        // A line that cannot be delivered (no window yet) is still on stdout
        // and in the file.
        let _ = self.app.emit(
            EMIT_LOG,
            LogLine {
                level: self.level,
                message: message.trim_end(),
            },
        );
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Takes a line of the webview's console into the log, at the viewer's
/// level number.
#[tauri::command]
pub fn log_cmd(level: u8, message: String) {
    match level {
        5 => tracing::error!(target: TARGET_WEBVIEW, "{message}"),
        4 => tracing::warn!(target: TARGET_WEBVIEW, "{message}"),
        2 => tracing::debug!(target: TARGET_WEBVIEW, "{message}"),
        1 => tracing::trace!(target: TARGET_WEBVIEW, "{message}"),
        _ => tracing::info!(target: TARGET_WEBVIEW, "{message}"),
    }
}
