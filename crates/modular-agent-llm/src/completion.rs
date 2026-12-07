use modular_agent_core::{
    AsModule, Error, Message, ModularAgent, Module, ModuleContext, ModuleData, ModuleOutput,
    ModuleSpec, Result, Value, ValueMap, async_trait, modular_agent,
};

use crate::provider::{ModelIdentifier, ProviderKind};
use crate::retry::RetryPolicy;
#[cfg_attr(
    not(any(feature = "openai", feature = "claude")),
    allow(unused_imports)
)]
use crate::trace::request_span;
#[cfg_attr(
    not(any(feature = "openai", feature = "claude")),
    allow(unused_imports)
)]
use tracing::Instrument;

#[cfg(feature = "openai")]
use crate::openai_client;

const CATEGORY: &str = "LLM";

const PORT_MESSAGE: &str = "message";
const PORT_PROMPT: &str = "prompt";
const PORT_RESPONSE: &str = "response";

const CONFIG_MAX_RETRIES: &str = "max_retries";
const CONFIG_MAX_TOKENS: &str = "max_tokens";
const CONFIG_MODEL: &str = "model";
const CONFIG_OPTIONS: &str = "options";
const CONFIG_RETRY_BASE_DELAY_MS: &str = "retry_base_delay_ms";
const CONFIG_SYSTEM: &str = "system";
const CONFIG_TEMPERATURE: &str = "temperature";
const CONFIG_TIMEOUT_SECS: &str = "timeout_secs";
const CONFIG_TOP_P: &str = "top_p";

const DEFAULT_CONFIG_MODEL: &str = "";

/// Text completion through a provider's legacy `/completions` endpoint.
///
/// Set a model explicitly; there is no default model. Compatible servers such as
/// LM Studio can be used if they implement this endpoint. For current OpenAI
/// models, use Chat or Responses instead.
///
/// # Model Format
/// - `lmstudio/qwen3-30b-a3b` - Uses a provider defined in `models.json`
///
/// # Ports
/// - Input `prompt`: Text to complete
/// - Output `message`: Assistant message containing the completion
/// - Output `response`: Raw completion response
///
/// # Configuration
/// - `model`: Required provider-prefixed model name (default: empty)
/// - `system`: System prompt prepended to the request
/// - `max_tokens`: Maximum output tokens. `0` uses the API default; a positive
///   value is clamped to the model's known limit (unknown models, including
///   most local ones, are left unclamped).
/// - `temperature`: Sampling temperature (-1: use API default)
/// - `top_p`: Nucleus sampling parameter (-1: use API default)
/// - `options`: Additional request options as JSON
/// - `max_retries`: Maximum automatic retries for retryable errors such as
///   rate limits, server overload, and timeouts (default: 2)
/// - `retry_base_delay_ms`: Base delay for exponential backoff between
///   retries; a server-provided Retry-After takes precedence (default: 1000)
/// - `timeout_secs`: Per-attempt deadline in seconds (default: 300, 0 = disabled)
#[modular_agent(
    title = "Completion",
    category = CATEGORY,
    inputs = [PORT_PROMPT],
    outputs = [PORT_MESSAGE, PORT_RESPONSE],
    string_config(name = CONFIG_MODEL, default = DEFAULT_CONFIG_MODEL),
    text_config(name = CONFIG_SYSTEM, default = ""),
    integer_config(name = CONFIG_MAX_TOKENS, title = "Max Tokens", default = 0, description = "0: use API default", detail),
    number_config(name = CONFIG_TEMPERATURE, title = "Temperature", default = -1.0, description = "-1: use API default (0.0-2.0)", detail),
    number_config(name = CONFIG_TOP_P, title = "Top P", default = -1.0, description = "-1: use API default (0.0-1.0)", detail),
    object_config(name = CONFIG_OPTIONS, title = "Options", description = "Additional request options as JSON", detail),
    integer_config(name = CONFIG_MAX_RETRIES, title = "Max Retries", default = 2, description = "Automatic retries for retryable errors", detail),
    integer_config(name = CONFIG_RETRY_BASE_DELAY_MS, title = "Retry Base Delay (ms)", default = 1000, description = "Base delay for exponential backoff", detail),
    integer_config(name = CONFIG_TIMEOUT_SECS, title = "Timeout (secs)", default = 300, description = "Per-attempt deadline; 0: disabled", detail),
    hint(width = 2, height = 2),
)]
pub struct CompletionModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for CompletionModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    // Unlike ChatModule, the Claude arm is a plain Err that consumes none of the
    // per-turn config snapshot, so the snapshot goes unused unless openai is
    // enabled (claude-only builds included).
    #[cfg_attr(not(feature = "openai"), allow(unused_variables))]
    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let config_model = self.configs()?.get_string_or_default(CONFIG_MODEL);
        if config_model.trim().is_empty() {
            return Err(Error::InvalidConfig(
                "Completion requires an explicit model for a provider supporting the legacy /completions endpoint. Use Chat or Responses for current OpenAI models.".into(),
            ));
        }

        // Parse model identifier to determine provider
        let model_id = ModelIdentifier::parse(&config_model)?;

        // Get prompt from value
        let prompt = value.as_str().unwrap_or("");
        if prompt.is_empty() {
            return Ok(());
        }

        // Get common configs
        let config = self.configs()?;
        let config_options = config.get_object_or_default(CONFIG_OPTIONS);
        let config_system = config.get_string_or_default(CONFIG_SYSTEM);
        let max_tokens = config.get_integer_or_default(CONFIG_MAX_TOKENS);
        let temperature = config.get_number_or_default(CONFIG_TEMPERATURE);
        let top_p = config.get_number_or_default(CONFIG_TOP_P);

        // Snapshot retry/timeout configs once per turn so a mid-turn config
        // change cannot alter an in-flight retry loop.
        let retry = RetryPolicy::from_configs(
            config.get_integer_or_default(CONFIG_MAX_RETRIES),
            config.get_integer_or_default(CONFIG_RETRY_BASE_DELAY_MS),
            config.get_integer_or_default(CONFIG_TIMEOUT_SECS),
        );

        // Resolve the model's output-token limit once per turn; `None` (unknown
        // model) leaves a configured max_tokens unclamped.
        let model_max_tokens = crate::capabilities::resolve_entry(&model_id).max_tokens;

        #[cfg_attr(
            not(any(feature = "openai", feature = "claude")),
            allow(unused_variables)
        )]
        let span = request_span(&model_id, false);
        // Route to appropriate provider
        match model_id.provider {
            #[cfg(feature = "claude")]
            ProviderKind::Claude => Err(Error::InvalidConfig(
                "Claude does not support text completions. Use ChatModule instead.".into(),
            )),
            #[cfg(feature = "openai")]
            ProviderKind::OpenAI => {
                self.process_openai(
                    ctx,
                    prompt,
                    &model_id,
                    config_options,
                    config_system,
                    max_tokens,
                    model_max_tokens,
                    temperature,
                    top_p,
                    retry,
                )
                .instrument(span)
                .await
            }
            #[allow(unreachable_patterns)]
            _ => Err(Error::InvalidConfig(format!(
                "Provider {:?} not enabled. Enable the corresponding feature.",
                model_id.provider
            ))),
        }
    }
}

impl CompletionModule {
    #[cfg(feature = "openai")]
    #[allow(clippy::too_many_arguments)]
    async fn process_openai(
        &mut self,
        ctx: ModuleContext,
        prompt: &str,
        model_id: &ModelIdentifier,
        config_options: ValueMap<String, Value>,
        config_system: String,
        max_tokens: i64,
        model_max_tokens: Option<u32>,
        temperature: f64,
        top_p: f64,
        retry: RetryPolicy,
    ) -> Result<()> {
        let client = openai_client::get_client(self.ma(), &model_id.config).await?;
        let model_name = model_id.model_name.as_str();

        // Build the prompt with system message if provided
        let full_prompt = if !config_system.is_empty() {
            format!("{}\n\n{}", config_system, prompt)
        } else {
            prompt.to_string()
        };

        let mut request = serde_json::json!({
            "model": model_name,
            "prompt": full_prompt,
        });

        openai_client::merge_options(&mut request, &config_options)?;
        if let Some(v) = crate::capabilities::clamp_max_tokens(max_tokens, model_max_tokens) {
            request["max_tokens"] = v.into();
        }
        if temperature >= 0.0 {
            request["temperature"] = temperature.into();
        }
        if top_p >= 0.0 {
            request["top_p"] = top_p.into();
        }

        let url = client.completions_url();
        let res: openai_client::CompletionResponse = retry
            .run(model_id, || client.post_json(&url, &request))
            .await?;

        let message = Message::assistant(res.choices[0].text.clone());
        self.output(ctx.clone(), PORT_MESSAGE.to_string(), message.into())
            .await?;

        let out_response = Value::from_serialize(&res)?;
        self.output(ctx, PORT_RESPONSE.to_string(), out_response)
            .await?;

        Ok(())
    }
}

#[cfg(all(test, feature = "openai"))]
mod tests {
    use super::*;
    use modular_agent_core::ConnectionSpec;
    use modular_agent_core::test_utils::{TestProbeModule, TraceCapture, probe_receiver};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn explicit_model_keeps_legacy_request_and_both_outputs() {
        let (capture, _guard) = TraceCapture::install();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = format!("completion-test-{}", addr.port());
        crate::models_config::test_support::register_test_provider(&provider,
            &serde_json::json!({"baseUrl": format!("http://{addr}/v1"), "api": "openai-completions"}).to_string());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (header_end, content_length) = loop {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
                if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..end]);
                    assert!(headers.starts_with("POST /v1/completions HTTP/1.1"));
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    break (end + 4, length);
                }
            };
            while bytes.len() < header_end + content_length {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap();
            assert_eq!(body["model"], "local-model");
            assert_eq!(body["prompt"], "System\n\nHello");
            assert_eq!(body["max_tokens"], 32);
            assert_eq!(body["temperature"], 0.2);
            assert_eq!(body["seed"], 7);
            assert!(body.get("reasoning_effort").is_none());
            let response = serde_json::json!({"id":"legacy-result", "choices":[{"text":"OK","index":0,"finish_reason":"stop"}]}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).as_bytes()).await.unwrap();
        });
        let ma = ModularAgent::init().unwrap();
        ma.ready().await.unwrap();
        let patch = ma.new_patch().unwrap();
        let mut spec = ma
            .get_module_definition(CompletionModule::DEF_NAME)
            .unwrap()
            .to_spec();
        spec.configs = Some(
            [
                (
                    "model".into(),
                    Value::string(format!("{provider}/local-model")),
                ),
                ("system".into(), Value::string("System")),
                ("max_tokens".into(), Value::integer(32)),
                ("temperature".into(), Value::number(0.2)),
                (
                    "options".into(),
                    Value::from_serialize(&serde_json::json!({"seed":7})).unwrap(),
                ),
            ]
            .into_iter()
            .collect(),
        );
        let module_id = ma.add_module(patch.clone(), spec).await.unwrap();
        let mut probes = Vec::new();
        for port in [PORT_MESSAGE, PORT_RESPONSE] {
            let probe = ma
                .add_module(
                    patch.clone(),
                    ma.get_module_definition(TestProbeModule::DEF_NAME)
                        .unwrap()
                        .to_spec(),
                )
                .await
                .unwrap();
            ma.add_connection(
                &patch,
                ConnectionSpec {
                    source: module_id.clone(),
                    source_handle: port.into(),
                    target: probe.clone(),
                    target_handle: "value".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            probes.push(probe);
        }
        ma.start_patch(&patch).await.unwrap();
        let message_rx = probe_receiver(&ma, &probes[0]).await.unwrap();
        let response_rx = probe_receiver(&ma, &probes[1]).await.unwrap();
        let module = ma.get_module(&module_id).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            module
                .lock()
                .await
                .process(
                    ModuleContext::new(),
                    PORT_PROMPT.into(),
                    Value::string("Hello"),
                )
                .await
                .unwrap();
            assert_eq!(
                message_rx
                    .recv()
                    .await
                    .unwrap()
                    .1
                    .as_message()
                    .unwrap()
                    .text(),
                "OK"
            );
            let response = serde_json::to_value(response_rx.recv().await.unwrap().1).unwrap();
            assert_eq!(response["id"], "legacy-result");
            assert_eq!(response["choices"][0]["text"], "OK");
            server.await.unwrap();
        })
        .await
        .unwrap();

        let span = &capture.entries("llm.request")[0];
        assert_eq!(span.field("provider"), Some(provider.as_str()));
        assert_eq!(span.field("model"), Some("local-model"));
        assert_eq!(span.field("stream"), Some("false"));

        ma.stop_patch(&patch).await.unwrap();
    }
}
