//! The Chat Completions wire format. Preserve provider-specific message fields.

use std::time::Duration;

use modular_agent_core::{Error, Result, Value};
use serde_json::{Value as Json, json};

use crate::{client, models};

fn messages(input: Value, system: &str) -> Result<Vec<Json>> {
    let mut messages = match input.to_json() {
        Json::String(content) => vec![json!({"role": "user", "content": content})],
        Json::Array(items)
            if !items.is_empty()
                && items
                    .iter()
                    .all(|m| m["role"].as_str().is_some_and(|s| !s.trim().is_empty())) =>
        {
            items
        }
        _ => {
            return Err(Error::InvalidValue(
                "message (expected a string or nonempty array of messages with roles)".into(),
            ));
        }
    };
    if !system.is_empty() {
        messages.insert(0, json!({"role": "system", "content": system}));
    }
    Ok(messages)
}

pub(crate) async fn complete(
    selector: String,
    system: String,
    options: Json,
    input: Value,
    timeout: Duration,
) -> Result<Value> {
    let Json::Object(options) = options else {
        return Err(Error::InvalidConfig("options must be an object".into()));
    };
    models::validate_options(&options).map_err(Error::InvalidConfig)?;
    let messages = messages(input, &system)?;
    let model = models::resolve(selector).await?;
    let mut body = model.options;
    body.extend(options);
    body.insert("model".into(), Json::String(model.id));
    body.insert("messages".into(), Json::Array(messages));
    body.insert("stream".into(), Json::Bool(false));
    let response = client::post(
        &model.base_url,
        "chat/completions",
        model.api_key.as_deref(),
        &Json::Object(body),
        timeout,
    )
    .await?;
    response_value(response)
}

// Core's patch decoder interprets PNG data URLs as images. A model may quote
// one as text or return one inside a provider extension. Keep those strings intact.
fn response_value(value: Json) -> Result<Value> {
    match value {
        Json::String(s) => Ok(Value::string(s)),
        Json::Array(items) => items
            .into_iter()
            .map(response_value)
            .collect::<Result<_>>()
            .map(Value::array),
        Json::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| Ok((key, response_value(value)?)))
            .collect::<Result<_>>()
            .map(Value::object),
        scalar => Value::from_json(scalar),
    }
}

pub(crate) fn first_message(response: &Value) -> Result<&Value> {
    response
        .get_array("choices")
        .and_then(|choices| choices.front())
        .and_then(|choice| choice.get("message"))
        .filter(|message| message.is_object())
        .ok_or_else(|| {
            Error::InvalidValue("Chat Completions response (expected choices[0].message)".into())
        })
}
