use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::value::Value;

const KEY_TYPE: &str = "type";
const KEY_VALUE: &str = "value";
const KEY_ERROR: &str = "error";

const TYPE_ITEM: &str = "item";
const TYPE_DONE: &str = "done";
const TYPE_ERROR: &str = "error";

/// One step of a stream that has an end: a value, the end, or a failure.
///
/// The engine does not know when a stream ends — only its source does — so
/// the end travels as an ordinary value. On a port a `StreamEvent` is an
/// object tagged by `type`:
///
/// ```json
/// { "type": "item", "value": 1 }
/// { "type": "done" }
/// { "type": "error", "error": "connection lost" }
/// ```
///
/// `done` and `error` are the tags the LLM `MessageEvent` uses for the same
/// two endings, so a consumer that only looks for the end can read either.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    Item { value: Value },
    Done,
    Error { error: String },
}

impl From<StreamEvent> for Value {
    /// Builds the object directly instead of going through JSON, so the
    /// carried value keeps its type (an image stays an image).
    fn from(event: StreamEvent) -> Self {
        let (kind, field) = match event {
            StreamEvent::Item { value } => (TYPE_ITEM, Some((KEY_VALUE, value))),
            StreamEvent::Done => (TYPE_DONE, None),
            StreamEvent::Error { error } => (TYPE_ERROR, Some((KEY_ERROR, Value::string(error)))),
        };
        let mut object = HashMap::from([(KEY_TYPE.to_string(), Value::string(kind))]);
        if let Some((key, value)) = field {
            object.insert(key.to_string(), value);
        }
        Value::from(object)
    }
}

impl TryFrom<Value> for StreamEvent {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let kind = value
            .get(KEY_TYPE)
            .and_then(|kind| kind.as_str())
            .ok_or_else(|| Error::InvalidValue("StreamEvent needs a string `type`".into()))?;
        match kind {
            TYPE_ITEM => value
                .get(KEY_VALUE)
                .cloned()
                .map(|value| StreamEvent::Item { value })
                .ok_or_else(|| Error::InvalidValue("StreamEvent `item` needs a `value`".into())),
            TYPE_DONE => Ok(StreamEvent::Done),
            TYPE_ERROR => value
                .get(KEY_ERROR)
                .and_then(|error| error.as_str())
                .map(|error| StreamEvent::Error {
                    error: error.to_string(),
                })
                .ok_or_else(|| {
                    Error::InvalidValue("StreamEvent `error` needs a string `error`".into())
                }),
            other => Err(Error::InvalidValue(format!(
                "Unknown StreamEvent type: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_value() {
        for event in [
            StreamEvent::Item {
                value: Value::integer(1),
            },
            StreamEvent::Done,
            StreamEvent::Error {
                error: "connection lost".to_string(),
            },
        ] {
            let value = Value::from(event.clone());
            assert_eq!(StreamEvent::try_from(value).unwrap(), event);
        }
    }

    #[test]
    fn value_form_matches_the_json_form() {
        let event = StreamEvent::Item {
            value: Value::string("a"),
        };
        assert_eq!(
            Value::from(event.clone()).to_json(),
            serde_json::to_value(&event).unwrap()
        );
        assert_eq!(
            Value::from(StreamEvent::Done).to_json(),
            serde_json::json!({ "type": "done" })
        );
    }

    #[test]
    fn item_keeps_the_type_of_its_value() {
        let error = Value::from(Error::Cancelled);
        let value = Value::from(StreamEvent::Item {
            value: error.clone(),
        });
        // JSON has no representation for an error value; the direct
        // conversion must not flatten it.
        let StreamEvent::Item { value } = StreamEvent::try_from(value).unwrap() else {
            panic!("expected an item");
        };
        assert!(matches!(value, Value::Error(_)));
    }

    #[test]
    fn endings_ignore_extra_fields() {
        let done = Value::from_json(serde_json::json!({ "type": "done", "message": "x" })).unwrap();
        assert_eq!(StreamEvent::try_from(done).unwrap(), StreamEvent::Done);
    }

    #[test]
    fn rejects_values_that_are_not_stream_events() {
        for json in [
            serde_json::json!(1),
            serde_json::json!({ "value": 1 }),
            serde_json::json!({ "type": "item" }),
            serde_json::json!({ "type": "error" }),
            serde_json::json!({ "type": "text_delta", "delta": "a" }),
        ] {
            let value = Value::from_json(json).unwrap();
            assert!(StreamEvent::try_from(value).is_err());
        }
    }
}
