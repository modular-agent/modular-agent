//! Logging through a `tracing` subscriber: to stdout, to a file in the log
//! directory and to the log viewer of the webview. Records written with `log`
//! by the libraries arrive through the same subscriber.

use std::fmt;
use std::io::{self, IsTerminal as _};

use serde::Serialize;
use tauri::plugin::TauriPlugin;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tracing::{Level, Metadata, Subscriber};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::format::{DefaultFields, FmtSpan, Writer};
use tracing_subscriber::fmt::{FormatFields, MakeWriter};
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
/// - only the errors of the execution trace (`modular_agent::trace`), which
///   say where they happened; the rest is for when a run is being looked
///   into (`RUST_LOG=info,modular_agent::trace=debug`);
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
         modular_agent::trace=error,\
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
    let installed = subscriber(
        filter,
        io::stdout,
        io::stdout().is_terminal(),
        log_file(app),
        WebviewWriter(app.clone()),
    )
    .try_init();
    if let Err(e) = installed {
        eprintln!("Failed to install the log subscriber: {e}");
    }
}

fn subscriber<O, F, V>(
    filter: EnvFilter,
    stdout: O,
    stdout_ansi: bool,
    file: Option<F>,
    webview: V,
) -> impl Subscriber + Send + Sync
where
    O: for<'a> MakeWriter<'a> + Send + Sync + 'static,
    F: for<'a> MakeWriter<'a> + Send + Sync + 'static,
    V: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    // A span is written when it closes, which is when everything recorded on
    // it is known.
    let stdout = tracing_subscriber::fmt::layer()
        .with_writer(stdout)
        .with_ansi(stdout_ansi)
        .with_span_events(FmtSpan::CLOSE);
    let file = file.map(|file| {
        tracing_subscriber::fmt::layer()
            .fmt_fields(FileFields::default())
            .with_writer(file)
            .with_ansi(false)
            .with_span_events(FmtSpan::CLOSE)
    });
    // The viewer shows the time and the level of a line itself.
    let webview = tracing_subscriber::fmt::layer()
        .fmt_fields(WebviewFields::default())
        .with_writer(webview)
        .with_ansi(false)
        .without_time()
        .with_level(false)
        .with_span_events(FmtSpan::CLOSE);
    tracing_subscriber::registry()
        .with(filter)
        .with(stdout)
        .with(file)
        .with(webview)
}

/// The default field format, under a type of the log file's own. A fmt layer
/// keeps the formatted fields of a span under the type of its field
/// formatter, so layers with the same one share them: each appends what is
/// recorded on the span, and all of them get the ANSI setting of the first.
#[derive(Default)]
struct FileFields(DefaultFields);

/// As [`FileFields`], for the log viewer.
#[derive(Default)]
struct WebviewFields(DefaultFields);

impl<'writer> FormatFields<'writer> for FileFields {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        self.0.format_fields(writer, fields)
    }
}

impl<'writer> FormatFields<'writer> for WebviewFields {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        self.0.format_fields(writer, fields)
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::field::Empty;

    use super::*;

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Output {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl<'a> MakeWriter<'a> for Output {
        type Writer = Output;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl io::Write for Output {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn each_output_formats_the_fields_of_a_span_itself() {
        let (stdout, file, webview) = (Output::default(), Output::default(), Output::default());
        let subscriber = subscriber(
            EnvFilter::new("trace"),
            stdout.clone(),
            true,
            Some(file.clone()),
            webview.clone(),
        );
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "llm.request",
                model = "m",
                stop_reason = Empty,
                input_tokens = Empty
            );
            let _entered = span.enter();
            span.record("stop_reason", "end_turn");
            span.record("input_tokens", 12);
            tracing::info!("inside");
        });

        for output in [&stdout, &file, &webview] {
            let text = output.text();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(
                lines.len(),
                2,
                "an event and the close of the span: {text:?}"
            );
            for line in lines {
                assert_eq!(line.matches("stop_reason").count(), 1, "{line:?}");
                assert_eq!(line.matches("input_tokens").count(), 1, "{line:?}");
            }
        }
        assert!(stdout.text().contains('\x1b'));
        assert!(!file.text().contains('\x1b'), "{:?}", file.text());
        assert!(!webview.text().contains('\x1b'), "{:?}", webview.text());
    }

    #[test]
    fn the_viewer_gets_a_line_without_time_and_level() {
        let (stdout, file, webview) = (Output::default(), Output::default(), Output::default());
        let subscriber = subscriber(
            EnvFilter::new("trace"),
            stdout.clone(),
            false,
            Some(file.clone()),
            webview.clone(),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: TARGET_WEBVIEW, "hello");
        });

        for output in [&stdout, &file] {
            let text = output.text();
            let (time, rest) = text.split_once(' ').unwrap();
            assert!(
                time.starts_with(|c: char| c.is_ascii_digit()) && time.ends_with('Z'),
                "{text:?}"
            );
            assert_eq!(rest.trim_start(), "WARN webview: hello\n");
        }
        assert_eq!(webview.text(), "webview: hello\n");
    }

    #[test]
    fn the_default_filter_keeps_only_the_errors_of_the_execution_trace() {
        let webview = Output::default();
        let subscriber = subscriber(
            EnvFilter::new(default_filter()),
            Output::default(),
            false,
            None::<Output>,
            webview.clone(),
        );
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(target: "modular_agent::trace", "module.process");
            span.in_scope(|| {
                tracing::warn!(target: "modular_agent::trace", "retrying");
                tracing::error!(target: "modular_agent::trace", node = "n1", "process failed");
            });
            drop(span);
            tracing::debug!(target: "modular_agent::patch", "from a Log node");
            tracing::debug!(target: "modular_agent_core::patch", "loading");
            tracing::info!(target: "modular_agent_core::patch", "loaded");
            tracing::warn!(
                target: "tao::platform_impl::platform::event_loop::runner",
                "RedrawEventsCleared emitted without explicit MainEventsCleared"
            );
        });

        assert_eq!(
            webview.text(),
            "modular_agent::trace: process failed node=\"n1\"\n\
             modular_agent::patch: from a Log node\n\
             modular_agent_core::patch: loaded\n"
        );
    }
}
