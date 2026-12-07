//! What a running patch reports through `tracing`: a span for each value a
//! module processes, each tool call and each LLM request, and events for the
//! values that pass through ports and for errors.
//!
//! Core only emits. Nothing is kept, and where the records go is up to the
//! subscriber the host installs. Everything is under one target,
//! [`TARGET`]: spans at INFO, values at DEBUG, errors at ERROR.
//!
//! An error or a warning names its place in its own fields rather than
//! leaving that to the span it is in: a filter that lets only those through
//! turns the spans off.

use std::fmt::{self, Write};

use crate::instance::InstanceId;
use crate::instance::InstanceLifetime;
use crate::value::Value;

/// The target of every span and event of a patch's execution.
pub const TARGET: &str = "modular_agent::trace";

/// Bytes of a value's text that a record carries before it is cut off.
const MAX_VALUE_LEN: usize = 2048;

/// Where a module is, in terms that still mean something once the module is
/// gone: the copies of a released instance leave nothing to look them up by.
#[derive(Clone, Debug, Default)]
pub(crate) struct TraceNode {
    pub(crate) patch: String,
    pub(crate) patch_name: Option<String>,
    pub(crate) node: String,
    pub(crate) instance: Option<String>,
}

/// `scoped:<id>` or `persistent:<key>`: the two kinds draw their values from
/// different places, so the value alone does not identify an instance.
pub(crate) fn instance_label(id: &InstanceId) -> String {
    let lifetime = match id.lifetime {
        InstanceLifetime::Persistent => "persistent",
        InstanceLifetime::Scoped => "scoped",
    };
    format!("{}:{}", lifetime, id.value)
}

/// The span of one value being processed by a module.
pub(crate) fn process_span(
    at: &TraceNode,
    module_id: &str,
    def_name: &str,
    flow: usize,
    port: &str,
) -> tracing::Span {
    tracing::info_span!(
        target: TARGET,
        "module.process",
        patch = at.patch,
        patch_name = at.patch_name,
        node = at.node,
        instance = at.instance,
        module = module_id,
        def = def_name,
        flow,
        port,
    )
}

/// A value as a record shows it: JSON-like text of at most
/// [`MAX_VALUE_LEN`] bytes, with images and tensors as a summary.
///
/// It is passed as a `Display` field, which a subscriber formats only when it
/// records the event, so a value nobody listens for is never turned into
/// text.
pub(crate) struct ValuePreview<'a>(pub(crate) &'a Value);

impl fmt::Display for ValuePreview<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = Bounded {
            f,
            left: MAX_VALUE_LEN,
            truncated: false,
        };
        match write_value(&mut out, self.0) {
            // The error only stopped the walk at the limit.
            Err(_) if out.truncated => Ok(()),
            r => r,
        }
    }
}

struct Bounded<'a, 'b> {
    f: &'a mut fmt::Formatter<'b>,
    left: usize,
    truncated: bool,
}

impl Write for Bounded<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() <= self.left {
            self.left -= s.len();
            return self.f.write_str(s);
        }
        let mut end = self.left;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.f.write_str(&s[..end])?;
        self.f.write_str("…")?;
        self.left = 0;
        self.truncated = true;
        Err(fmt::Error)
    }
}

fn write_value(out: &mut Bounded<'_, '_>, value: &Value) -> fmt::Result {
    match value {
        Value::Unit => out.write_str("null"),
        Value::Boolean(b) => write!(out, "{b}"),
        Value::Integer(i) => write!(out, "{i}"),
        Value::Number(n) => write!(out, "{n}"),
        Value::String(s) => write!(out, "{:?}", s.as_str()),
        #[cfg(feature = "image")]
        Value::Image(image) => {
            write!(out, "<image {}x{}>", image.get_width(), image.get_height())
        }
        Value::Array(items) => {
            out.write_char('[')?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.write_str(", ")?;
                }
                write_value(out, item)?;
            }
            out.write_char(']')
        }
        Value::Object(map) => {
            // Sorted: the map has no order of its own, and records of the
            // same value should read the same.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.write_char('{')?;
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.write_str(", ")?;
                }
                write!(out, "{:?}: ", key.as_str())?;
                write_value(out, &map[key])?;
            }
            out.write_char('}')
        }
        Value::Tensor(tensor) => write!(out, "<tensor len={}>", tensor.len()),
        #[cfg(feature = "llm")]
        Value::Message(message) => {
            write!(out, "<message {}", message.role)?;
            if let Some(calls) = &message.tool_calls {
                out.write_str(" tool_calls=[")?;
                for (i, call) in calls.iter().enumerate() {
                    if i > 0 {
                        out.write_str(", ")?;
                    }
                    out.write_str(&call.function.name)?;
                }
                out.write_char(']')?;
            }
            write!(out, "> {:?}", message.content.text())
        }
        Value::Error(e) => write!(out, "<error {e}>"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn preview(value: &Value) -> String {
        ValuePreview(value).to_string()
    }

    #[test]
    fn writes_values_as_json_like_text() {
        let value = Value::object(
            [
                ("b".to_string(), Value::integer(2)),
                (
                    "a".to_string(),
                    Value::array([Value::string("x\ny"), Value::Unit].into_iter().collect()),
                ),
            ]
            .into_iter()
            .collect(),
        );
        assert_eq!(preview(&value), r#"{"a": ["x\ny", null], "b": 2}"#);
    }

    #[test]
    fn cuts_a_long_value_at_the_limit() {
        let text = preview(&Value::string("あ".repeat(MAX_VALUE_LEN)));
        assert!(text.ends_with('…'));
        assert!(text.len() <= MAX_VALUE_LEN + '…'.len_utf8());
        // The opening quote, then whole characters only.
        assert!(text.trim_end_matches('…')[1..].chars().all(|c| c == 'あ'));
    }

    #[test]
    fn stops_walking_an_array_at_the_limit() {
        let items = (0..100_000).map(Value::integer).collect();
        let text = preview(&Value::array(items));
        assert!(text.ends_with('…'));
        assert!(text.len() <= MAX_VALUE_LEN + '…'.len_utf8());
    }

    #[test]
    fn summarizes_a_tensor() {
        let value = Value::Tensor(Arc::new(vec![0.0; 1536]));
        assert_eq!(preview(&value), "<tensor len=1536>");
    }

    #[cfg(feature = "image")]
    #[test]
    fn summarizes_an_image() {
        let image = photon_rs::PhotonImage::new(vec![0; 4 * 3 * 2], 3, 2);
        assert_eq!(preview(&Value::Image(Arc::new(image))), "<image 3x2>");
    }
}
