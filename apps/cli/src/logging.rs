//! Logging to stderr through a `tracing` subscriber: its text format, or one
//! JSON object per line for container log pipelines. Records written with
//! `log` by the libraries arrive through the same subscriber.

use std::fmt;
use std::io::IsTerminal as _;

use clap::ValueEnum;
use serde_json::Value as JsonValue;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_log::NormalizeEvent as _;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::{FmtSpan, JsonFields, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, FormattedFields};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

/// Without `RUST_LOG`, show the converted runtime events and Log node records
/// (`modular_agent::events`, `modular_agent::patch`) and only warnings from
/// everything else. Filter directives match target prefixes, so this leaves
/// out `modular_agent_core::*`. The execution trace (`modular_agent::trace`)
/// is off: its errors are already logged from the core events, and the rest
/// is for when a run is being looked into.
const DEFAULT_FILTER: &str = "warn,modular_agent::=info,modular_agent::trace=off";

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum LogFormat {
    #[default]
    Text,
    Json,
}

pub(crate) fn init(format: LogFormat) {
    let filter = match std::env::var("RUST_LOG") {
        Ok(directives) if !directives.is_empty() => EnvFilter::new(directives),
        _ => EnvFilter::new(DEFAULT_FILTER),
    };
    let registry = tracing_subscriber::registry().with(filter);
    // A span is written when it closes, which is when everything recorded on
    // it (an LLM request's token usage, a tool call's instance) is known.
    match format {
        LogFormat::Text => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_ansi(std::io::stderr().is_terminal())
                    .with_span_events(FmtSpan::CLOSE),
            )
            .init(),
        LogFormat::Json => registry
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_ansi(false)
                    .with_span_events(FmtSpan::CLOSE)
                    .fmt_fields(JsonFields::new())
                    .event_format(JsonLines),
            )
            .init(),
    }
}

/// Writes each event as one line of [`json_line`]. The fields of the spans
/// the event happened in come first, outermost span first, then the event's
/// own; a later field of the same name replaces an earlier one.
struct JsonLines;

impl<S, N> FormatEvent<S, N> for JsonLines
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        // A record that came through `log` carries its own target.
        let normalized = event.normalized_metadata();
        let meta = normalized.as_ref().unwrap_or_else(|| event.metadata());

        let mut fields = EventFields::default();
        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                // With `JsonFields`, a span's fields are kept as the text of
                // a JSON object.
                let extensions = span.extensions();
                let Some(of_span) = extensions.get::<FormattedFields<N>>() else {
                    continue;
                };
                if let Ok(JsonValue::Object(map)) = serde_json::from_str(&of_span.fields) {
                    for (key, value) in map {
                        fields.set(&key, value);
                    }
                }
                fields.set("span", span.name().into());
            }
        }
        event.record(&mut fields);

        let timestamp = format!("{:.3}", jiff::Timestamp::now());
        let line = json_line(
            &timestamp,
            *meta.level(),
            &fields.message,
            meta.target(),
            &fields.fields,
        );
        writeln!(writer, "{line}")
    }
}

#[derive(Default)]
struct EventFields {
    message: String,
    fields: Vec<(String, JsonValue)>,
}

impl EventFields {
    fn set(&mut self, key: &str, value: JsonValue) {
        match self.fields.iter_mut().find(|(k, _)| k == key) {
            Some((_, slot)) => *slot = value,
            None => self.fields.push((key.to_string(), value)),
        }
    }

    fn record(&mut self, field: &Field, value: JsonValue) {
        match field.name() {
            "message" => {
                self.message = match value {
                    JsonValue::String(s) => s,
                    other => other.to_string(),
                }
            }
            // What `tracing-log` adds to a `log` record: where it was
            // written, which the target already says.
            name if name.starts_with("log.") => {}
            "time.busy" => self.set_millis("busy_ms", field.name(), value),
            "time.idle" => self.set_millis("idle_ms", field.name(), value),
            name => self.set(name, value),
        }
    }

    /// A closed span's timing, which the fmt layer hands over as text
    /// (`102µs`), as a number of milliseconds under `key`. Text that does not
    /// read as a duration stays as it came, under `name`.
    fn set_millis(&mut self, key: &str, name: &str, value: JsonValue) {
        match value.as_str().and_then(millis) {
            Some(ms) => self.set(key, ms.into()),
            None => self.set(name, value),
        }
    }
}

/// Milliseconds from what tracing-subscriber writes for a span's timing: a
/// number followed by `ns`, `µs`, `ms` or `s`.
fn millis(text: &str) -> Option<f64> {
    let unit = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let number: f64 = text[..unit].parse().ok()?;
    let ms = match &text[unit..] {
        "ns" => number / 1e6,
        "µs" => number / 1e3,
        "ms" => number,
        "s" => number * 1e3,
        _ => return None,
    };
    // The text has at most two decimals of a nanosecond; rounding to that
    // keeps the conversion from being written as 0.013900000000000001.
    Some((ms * 1e8).round() / 1e8)
}

impl Visit for EventFields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record(field, format!("{value:?}").into());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record(field, value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record(field, value.into());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record(field, value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record(field, value.into());
    }
}

/// One log line in the flat shape cloud log pipelines read without extra
/// configuration: `timestamp`, `severity`, `message`, `target`, then the
/// record's fields at the top level.
///
/// Written field by field rather than through a `serde_json::Map`, which
/// sorts its keys (serde_json's `preserve_order` would change map ordering
/// for the whole workspace); each value is still escaped by serde_json.
fn json_line(
    timestamp: &str,
    level: Level,
    message: &str,
    target: &str,
    fields: &[(String, JsonValue)],
) -> String {
    let mut line = String::from("{");
    let mut push = |key: &str, value: &JsonValue| {
        if line.len() > 1 {
            line.push(',');
        }
        line.push_str(&JsonValue::from(key).to_string());
        line.push(':');
        line.push_str(&value.to_string());
    };
    push("timestamp", &timestamp.into());
    push("severity", &severity(level).into());
    push("message", &message.into());
    push("target", &target.into());
    for (key, value) in fields {
        push(key, value);
    }
    line.push('}');
    line
}

/// Cloud Logging's severity names; it reads `WARN` as unknown.
fn severity(level: Level) -> &'static str {
    match level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARNING",
        Level::INFO => "INFO",
        Level::DEBUG | Level::TRACE => "DEBUG",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_line_flattens_fields() {
        let line = json_line(
            "2026-10-03T08:00:00.123Z",
            Level::WARN,
            "said \"hi\"",
            "modular_agent::patch",
            &[
                ("patch".to_string(), "bugs/triage".into()),
                ("module".to_string(), "m1".into()),
                ("flow".to_string(), 7.into()),
            ],
        );
        assert!(
            line.starts_with(r#"{"timestamp":"2026-10-03T08:00:00.123Z","severity":"WARNING","#),
            "{line}"
        );
        let json: JsonValue = serde_json::from_str(&line).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "timestamp": "2026-10-03T08:00:00.123Z",
                "severity": "WARNING",
                "message": "said \"hi\"",
                "target": "modular_agent::patch",
                "patch": "bugs/triage",
                "module": "m1",
                "flow": 7,
            })
        );
    }

    #[test]
    fn a_later_field_replaces_an_earlier_one_of_the_same_name() {
        let mut fields = EventFields::default();
        fields.set("module", "1".into());
        fields.set("port", "in".into());
        fields.set("module", "2".into());
        assert_eq!(
            fields.fields,
            [
                ("module".to_string(), JsonValue::from("2")),
                ("port".to_string(), JsonValue::from("in")),
            ]
        );
    }

    #[test]
    fn millis_reads_each_unit() {
        assert_eq!(millis("999ns"), Some(0.000999));
        assert_eq!(millis("9.99ns"), Some(0.00000999));
        assert_eq!(millis("102µs"), Some(0.102));
        assert_eq!(millis("13.9µs"), Some(0.0139));
        assert_eq!(millis("1.50ms"), Some(1.5));
        assert_eq!(millis("12.3s"), Some(12300.0));
        assert_eq!(millis("soon"), None);
        assert_eq!(millis("5min"), None);
    }

    #[test]
    fn a_span_timing_becomes_a_number_of_milliseconds() {
        let mut fields = EventFields::default();
        fields.set_millis("busy_ms", "time.busy", "102µs".into());
        fields.set_millis("idle_ms", "time.idle", "soon".into());
        assert_eq!(
            fields.fields,
            [
                ("busy_ms".to_string(), JsonValue::from(0.102)),
                ("time.idle".to_string(), JsonValue::from("soon")),
            ]
        );
    }

    #[test]
    fn trace_maps_to_debug() {
        assert_eq!(severity(Level::TRACE), "DEBUG");
        assert_eq!(severity(Level::ERROR), "ERROR");
    }
}
