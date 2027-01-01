use std::time::Duration;

use modular_agent_core::{
    AsModule, Error, ModularAgent, Module, ModuleContext, ModuleData, ModuleOutput, ModuleSpec,
    Result, Value, async_trait, modular_agent,
};

use crate::chat_completions;

const MESSAGE: &str = "message";
const TEXT: &str = "text";
const RESPONSE: &str = "response";
const MODEL: &str = "model";
const SYSTEM: &str = "system";
const OPTIONS: &str = "options";
const TIMEOUT: &str = "timeout_secs";

/// Send a prompt or conversation to an OpenAI-compatible Chat Completions endpoint.
///
/// Each input starts one independent request. Supply the full conversation for
/// multi-turn chat. Configure providers and API keys in `models.json` in your
/// user or workspace `.modular_agent` directory. Changes apply on the next input.
///
/// # Ports
/// - Input `message` accepts a string (one user message) or an array of messages with roles.
/// - Output `text` emits the first assistant reply's content when it is a string.
/// - Output `message` emits the first reply object including any tool calls.
/// - Output `response` emits the complete JSON response, including usage and all choices.
/// - Output `err` reports configuration, input, request and response errors.
///
/// # Configuration
/// - `model` selects a provider and model, e.g. `openai/gpt-5-mini`.
/// - `system` prepends a system message when nonempty.
/// - `options` overrides provider and model request options. The module sets
///   `model`, `messages` and `stream` itself.
/// - `timeout_secs` limits the HTTP request in seconds (default 120).
///
/// # Example
/// Send `"Translate 'hello' into Italian"` and connect `text` to a display.
#[modular_agent(
    title = "Chat Completions",
    category = "LLM",
    inputs = [MESSAGE],
    outputs = [TEXT, MESSAGE, RESPONSE],
    string_config(name = MODEL, default = "openai/gpt-5-mini"),
    text_config(name = SYSTEM, default = ""),
    object_config(name = OPTIONS, detail),
    integer_config(name = TIMEOUT, default = 120, detail),
)]
struct ChatCompletionsModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ChatCompletionsModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let config = self.configs()?;
        let seconds = config.get_integer(TIMEOUT)?;
        if seconds <= 0 {
            return Err(Error::InvalidConfig("timeout_secs must be positive".into()));
        }
        let request = chat_completions::complete(
            config.get_string(MODEL)?,
            config.get_string(SYSTEM)?,
            config.get(OPTIONS)?.to_json(),
            value,
            Duration::from_secs(seconds as u64),
        );
        let response = match ctx.cancel_token() {
            Some(token) => match token.run_until_cancelled(request).await {
                Some(result) => result?,
                None => return Ok(()),
            },
            None => request.await?,
        };
        let message = chat_completions::first_message(&response)?;
        if let Some(content) = message.get("content").filter(|v| v.is_string()) {
            self.output(ctx.clone(), TEXT, content.clone()).await?;
        }
        self.output(ctx.clone(), MESSAGE, message.clone()).await?;
        self.output(ctx, RESPONSE, response).await
    }
}
