//! Opt-in nodes for the editable patches in examples/streams.

use modular_agent_core::{
    AsModule, Error, ModularAgent, ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Result,
    StreamReceiver, StreamStart, Value, async_trait, modular_agent,
};
use serde_json::{Value as Json, json};

use crate::stream::{MatchByKey, filter_map};

const CATEGORY: &str = "Examples/Streams";
const VALUE: &str = "value";

/// Double each integer, keeping the input stream's boundaries.
/// A non-integer or overflow interrupts the stream and sends an error to `err`.
///
/// # Ports
/// - Input `value` accepts integers.
/// - Output `value` sends their doubles.
#[modular_agent(
    name = "examples::streams::Double",
    title = "Map (×2)",
    category = CATEGORY,
    inputs = [VALUE],
    outputs = [VALUE],
)]
struct Double {
    data: ModuleData,
}

#[async_trait]
impl AsModule for Double {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        let output = self.open_sequence(start.ctx, VALUE).await?;
        Ok(Some(filter_map(output, |value| {
            let Value::Integer(n) = value else {
                return Err(Error::InvalidValue("integer".into()));
            };
            let doubled = n
                .checked_mul(2)
                .ok_or_else(|| Error::InvalidValue("doubled integer".into()))?;
            Ok(Some(Value::integer(doubled)))
        })))
    }
}

/// Keep even integers. A stream with no matches still closes normally.
///
/// # Ports
/// - Input `value` accepts integers.
/// - Output `value` sends the even ones in order.
#[modular_agent(
    name = "examples::streams::Even",
    title = "Filter (even)",
    category = CATEGORY,
    inputs = [VALUE],
    outputs = [VALUE],
)]
struct Even {
    data: ModuleData,
}

#[async_trait]
impl AsModule for Even {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        let output = self.open_sequence(start.ctx, VALUE).await?;
        Ok(Some(filter_map(output, |value| match value {
            Value::Integer(n) => Ok((n % 2 == 0).then_some(value)),
            _ => Err(Error::InvalidValue("integer".into())),
        })))
    }
}

/// Match requests and replies by string key, in either arrival order.
/// Each side can have only one pending value per key. Stopping clears pending values.
///
/// # Ports
/// - Inputs `left` and `right` each take a pair `[key, payload]`.
/// - Output `value` sends `[left payload, right payload]` when both arrive.
#[modular_agent(
    name = "examples::streams::Match",
    title = "Match by key",
    category = CATEGORY,
    inputs = ["left", "right"],
    outputs = [VALUE],
)]
struct Match {
    data: ModuleData,
    pending: MatchByKey<String>,
}

#[async_trait]
impl AsModule for Match {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            pending: MatchByKey::default(),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        let Some(mut fields) = value.into_array().filter(|fields| fields.len() == 2) else {
            return Err(Error::InvalidValue("[key, payload]".into()));
        };
        let (Some(Value::String(key)), Some(payload)) = (fields.pop_front(), fields.pop_front())
        else {
            return Err(Error::InvalidValue("[key, payload]".into()));
        };
        if let Some(pair) = self.pending.insert(&port, key.to_string(), payload)? {
            self.output(ctx, VALUE, pair).await?;
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.pending = MatchByKey::default();
        Ok(())
    }
}

/// Return a single 1 for each `-1`, an empty stream for each `-2`, and nothing otherwise.
///
/// # Ports
/// - Input `array` accepts a completed collection.
/// - Output `value` connects back to Collect.
#[modular_agent(
    name = "examples::streams::Feedback",
    title = "Feedback",
    category = CATEGORY,
    inputs = ["array"],
    outputs = [VALUE],
)]
struct Feedback {
    data: ModuleData,
}

#[async_trait]
impl AsModule for Feedback {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let items = value
            .as_array()
            .ok_or_else(|| Error::InvalidValue("array".into()))?;
        for item in items {
            match item {
                Value::Integer(-1) => self.output(ctx.clone(), VALUE, Value::integer(1)).await?,
                Value::Integer(-2) => {
                    self.open_sequence(ctx.clone(), VALUE)
                        .await?
                        .finish()
                        .await?
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Simulate a weather conversation for Kyoto and Sapporo without a network service.
/// Kyoto needs an extra call for the chance of rain.
///
/// # Ports
/// - Input `conversation` accepts a recipient `to` and a `messages` array starting with a city question.
/// - Output `request` sends the conversation with its next tool call.
/// - Output `reply` sends only the final answer and recipient.
#[modular_agent(
    name = "examples::streams::Inference",
    title = "Inference (mock)",
    category = CATEGORY,
    inputs = ["conversation"],
    outputs = ["request", "reply"],
)]
struct Inference {
    data: ModuleData,
}

#[async_trait]
impl AsModule for Inference {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let mut conversation = value.to_json();
        let messages = history(&conversation)?;
        let city = &messages[0]["question"];
        let call = match messages.len() {
            1 => json!({"id": "x", "tool": "weather", "city": city}),
            3 if city == "Kyoto" => json!({"id": "y", "tool": "rain", "city": city}),
            3 | 5 => {
                let answers: Vec<_> = messages
                    .iter()
                    .filter_map(|m| m["result"].as_str())
                    .collect();
                let reply = json!({"to": conversation["to"], "text": answers.join(", ")});
                return self.output(ctx, "reply", Value::from_json(reply)?).await;
            }
            _ => return Err(Error::InvalidValue("weather history".into())),
        };
        conversation["call"] = call;
        self.output(ctx, "request", Value::from_json(conversation)?)
            .await
    }
}

fn history(conversation: &Json) -> Result<&[Json]> {
    conversation["messages"]
        .as_array()
        .filter(|messages| {
            conversation["to"].is_string()
                && matches!(
                    messages.first().and_then(|m| m["question"].as_str()),
                    Some("Kyoto" | "Sapporo")
                )
        })
        .map(Vec::as_slice)
        .ok_or_else(|| Error::InvalidValue("weather conversation".into()))
}

/// Hold weather calls until you choose one to complete. Stopping clears the queue.
///
/// # Ports
/// - Input `request` accepts a conversation from Inference.
/// - Input `finish` selects a zero-based index in the current pending list.
/// - Output `conversation` returns that conversation with the call and its result appended.
#[modular_agent(
    name = "examples::streams::Tools",
    title = "Tools (mock)",
    category = CATEGORY,
    inputs = ["request", "finish"],
    outputs = ["conversation"],
)]
struct Tools {
    data: ModuleData,
    pending: Vec<(ModuleContext, Json)>,
}

#[async_trait]
impl AsModule for Tools {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            pending: Vec::new(),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        if port == "request" {
            let conversation = value.to_json();
            history(&conversation)?;
            self.pending.push((ctx, conversation));
            return Ok(());
        }
        let index = match value {
            Value::Integer(n) => usize::try_from(n).ok(),
            _ => None,
        }
        .filter(|&i| i < self.pending.len())
        .ok_or_else(|| Error::InvalidValue("pending index".into()))?;
        let (ctx, mut conversation) = self.pending.remove(index);
        let call = conversation
            .as_object_mut()
            .and_then(|obj| obj.remove("call"))
            .ok_or_else(|| Error::InvalidValue("weather call".into()))?;
        let text = match (call["tool"].as_str(), call["city"].as_str()) {
            (Some("weather"), Some("Kyoto")) => "Sunny in Kyoto",
            (Some("weather"), Some("Sapporo")) => "Snow in Sapporo",
            (Some("rain"), Some("Kyoto")) => "20% chance of rain",
            _ => return Err(Error::InvalidValue("weather call".into())),
        };
        let result = json!({"id": call["id"], "result": text});
        let messages = conversation["messages"]
            .as_array_mut()
            .ok_or_else(|| Error::InvalidValue("messages".into()))?;
        messages.extend([call, result]);
        self.output(ctx, "conversation", Value::from_json(conversation)?)
            .await
    }

    async fn stop(&mut self) -> Result<()> {
        self.pending.clear();
        Ok(())
    }
}
