# Chat Completions

Use **LLM → Chat Completions** in Desktop or run the [example patch](../../examples/llm/chat.json) with the CLI. Both default builds include `modular-agent-llm`. If you have a saved custom build, select it with `ma-config` and rebuild.

## Try it

1. Copy [models.json.sample](models.json.sample) to `~/.modular_agent/models.json` or the workspace's `.modular_agent/models.json`. Keep any existing providers when editing the file.
2. For OpenAI, set `OPENAI_API_KEY` in the environment of the app. For a local server, set its `baseUrl` and use its model ID, for example `ollama/gemma3:12b`. Change the example patch's `model` before sending input to a different provider.
3. From the repository root, run the following command, enter a question on one line, and wait for the answer before closing stdin.

```sh
cargo run -p modular-agent-cli -- run examples/llm/chat.json
```

To send a conversation, add `--json` after `run` and paste one JSON array per line.

```json
[{"role":"user","content":"My name is Ada."},{"role":"assistant","content":"Hello Ada!"},{"role":"user","content":"What is my name?"}]
```

Each input makes one non-streaming request. The caller supplies any previous turns. The module does not run tools or retry requests.

## Ports

| Port | Direction | Value |
| --- | --- | --- |
| `message` | In | A string becomes a user message. A nonempty array supplies the messages in order, including their roles and custom fields. |
| `text` | Out | The first reply's content if it is a string. A tool call with null content skips this port. |
| `message` | Out | The first choice's message, including fields such as `tool_calls` and `reasoning_content`. |
| `response` | Out | The complete response object with all choices and usage data. |
| `err` | Out | Configuration, input, HTTP, timeout or malformed response errors. Cancelling the flow stops the request without a reply. |

## Node settings

| Setting | Default | Meaning |
| --- | --- | --- |
| `model` | `openai/gpt-5-mini` | Only the first slash separates the provider from the model. For `local/org/model` the server receives `org/model`. |
| `system` | Empty | When set, prepend a system message even if the input already contains one. |
| `options` | `{}` | Extra request fields such as `temperature`, `max_completion_tokens` or `response_format`. |
| `timeout_secs` | `120` | Positive HTTP timeout in seconds, including reading the response. |

## Provider settings

The module reads the user's `models.json` first (`MA_CONFIG_DIR` overrides `~/.modular_agent`), then the workspace's. A workspace provider replaces the entire entry with the same name, including its key and options. Use trusted workspace files and store keys as environment references such as `${OPENAI_API_KEY}`.

- `openai` defaults to `https://api.openai.com/v1`. For a custom provider set `api` to `openai-completions` and supply the API root as `baseUrl`. The module appends `/chat/completions`.
- An omitted or empty `apiKey` sends no Authorization header. A missing environment variable in the selected provider's key is an error.
- `models` is optional. An unlisted model uses the provider defaults. Existing metadata such as `contextWindow`, `maxTokens` and `cost` stays out of the request. Claude and `anthropic-messages` entries can coexist in the file but cannot be selected for Chat Completions.
- Each top-level key in `options` is taken from the node, then the matching model, then the provider, in order of preference. Nested objects are replaced as a whole. The keys `model`, `messages` and `stream` are reserved at every level.
- Comments and trailing commas are accepted. Edits apply on the next input. An invalid configuration blocks new requests until corrected. Requests in progress keep their original settings.

Run `cargo test -p modular-agent-llm` to exercise the module with a local mock server.
