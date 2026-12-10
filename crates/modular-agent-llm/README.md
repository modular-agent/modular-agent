# LLM Modules for Modular Agent

LLM integration library providing chat, completion, embeddings, and responses modules for OpenAI and Claude (Anthropic).

## Features

- **ChatModule** - Multi-provider chat with streaming and tool support (OpenAI/Claude)
- **ResponsesModule** - OpenAI Responses API with server-side conversation state
- **CompletionModule** - Legacy text completion (explicit model required)
- **EmbeddingsModule** - Vector embeddings (OpenAI)
- **Chat Completions Listener / Reply** - Serve a patch as an OpenAI-compatible model, for chat UIs and OpenAI clients
- **Message Modules** - Message accumulation and formatting utilities
- **Doc Modules** - Text processing (NFKC normalization, chunking)

## Default models

| Module | Default model |
| --- | --- |
| Chat | `openai/gpt-6-luna` |
| Responses | `openai/gpt-6.1-terra` |
| Embeddings | `openai/text-embedding-3-small` |
| Completion | Empty; set a model explicitly |

Saved patches keep their explicit model settings. These defaults apply to new nodes.

The built-in capability table also includes `openai/gpt-6.2-astra` and
`openai/gpt-6.2-sol`, with model limits, pricing, and thinking levels from `low`
through `max`. They reject `none` reasoning; `thinking_level: "minimal"` is
clamped to `low`. Use Responses for tool calling with these models.

On the official OpenAI endpoint, Luna's Chat tool calls require
`reasoning_effort: "none"`. When tools are present, Chat supplies this value if
unspecified; a conflicting explicit effort produces a configuration error.
Use `thinking_level: "minimal"` (maps to `none`) or Responses for tools with
reasoning. This adjustment does not apply to local or other compatible endpoints,
including an overridden `openai` base URL.

Completion retains the legacy `/completions` API for compatible servers such as
LM Studio. Configure a provider in `models.json` and select its model explicitly
(e.g. `lmstudio/gemma-4-26b-a4b-it-qat`). The server must support `/completions`;
Chat support alone is insufficient. An empty model is a configuration error.
For current OpenAI models, use Chat or Responses instead.

## Installation

```toml
[dependencies]
modular-agent-llm = "0.36"
```

## Model Prefix

Use `provider/model-name` format to select the provider:

- `openai/gpt-6.1-terra` - OpenAI
- `claude/claude-sonnet-4-5-20250514` - Claude (Anthropic)
- `lmstudio/qwen3-30b-a3b` - a provider defined in `models.json`

A provider prefix is required. Only the first `/` separates it, so
`openai/qwen/qwen3-vl-8b` sends the model name `qwen/qwen3-vl-8b`.

## models.json

Endpoints, API keys and per-model limits are configured in `models.json`, in
the same shape as Pi's `models.json`. Two files are read:

1. `~/.modular_agent/models.json` — the user's config directory, which the
   `MA_CONFIG_DIR` environment variable moves
2. `.modular_agent/models.json` in the working directory — the workspace for
   the desktop app and `ma --workspace` (the same file as 1 when the workspace
   is the home directory, the desktop app's default)

A provider defined in the second file replaces the one with the same ID in
the first. The files are read once, when a model is first used, so restart
the app (or `ma`) after editing them. If either file is invalid, every model
fails with the file's error; nothing falls back to the default endpoints.

Comments (`//`, `/* */`) and trailing commas are allowed.
[models.json.sample](models.json.sample) is a template with OpenAI, Claude
and LM Studio commented out: copy it, uncomment what you use and fill in the
values.

```json
{
  "providers": {
    "openai": { "apiKey": "${OPENAI_API_KEY}" },
    "claude": {
      "apiKey": "${ANTHROPIC_API_KEY}",
      "models": [{ "id": "claude-sonnet-4-6", "cost": { "input": 2.5, "output": 12.5 } }]
    },
    "lmstudio": {
      "baseUrl": "http://localhost:1234/v1",
      "api": "openai-completions",
      "models": [
        {
          "id": "qwen3-30b-a3b",
          "reasoning": true,
          "input": ["text", "image"]
        }
      ]
    }
  }
}
```

### Providers

`openai` and `claude` are built in and work without an entry. Any other ID
defines a custom provider, used as `<id>/<model>`.

| Field | Description |
| ----- | ----------- |
| `baseUrl` | Endpoint. Required for custom providers; built-ins default to `https://api.openai.com/v1` and `https://api.anthropic.com`. OpenAI-style URLs include `/v1`, Anthropic ones do not |
| `api` | Custom providers only (required): `openai-completions` or `anthropic-messages` |
| `apiKey` | A literal key or `${VAR}`. Omitted: requests are sent without authentication |
| `name` | Display name (informational) |
| `models` | Model entries, below |

Environment variables are read only through `${VAR}`: `OPENAI_API_KEY`,
`ANTHROPIC_API_KEY` and the like are not picked up on their own.

### Ollama

Ollama's native API is not supported. Use its OpenAI-compatible endpoint as a
custom provider; named `ollama`, it keeps `ollama/<model>` strings working:

```json
{
  "providers": {
    "ollama": {
      "baseUrl": "http://localhost:11434/v1",
      "api": "openai-completions",
      "models": [{ "id": "qwen3:8b", "contextWindow": 32768, "input": ["text", "image"] }]
    }
  }
}
```

Nothing is read from the server, so list the models whose limits, image
input or thinking support matter. An `ollama` entry without `api`, or with
`"api": "ollama"`, is an error.

### Models

An entry applies to the model whose name equals `id` under that provider. For
a model the built-in table knows (current Claude and OpenAI models on the
built-in providers), only the fields you set are overridden.

| Field | Description |
| ----- | ----------- |
| `id` | Model name sent to the API (required) |
| `name` | Display name (informational) |
| `contextWindow` | Context window in tokens. Metadata only: it is not sent to the server and does not change the context length a local server (e.g. LM Studio) loads the model with |
| `maxTokens` | Output token limit; the `max_tokens` config is clamped to it, and Claude uses it as the default. Not a server setting either |
| `input` | `["text"]` or `["text", "image"]`; images are dropped for text-only models |
| `reasoning` | `true` enables the `thinking_level` config with the API's default levels (minimal–high); `false` disables it |
| `thinkingLevelMap` | Per level (`minimal`, `low`, `medium`, `high`, `xhigh`, `max`): a string is the value sent to the API (OpenAI `reasoning_effort`, Claude `effort`), `null` removes the level. `xhigh` and `max` are available only when mapped |
| `cost` | USD per million tokens: `input`, `output` (required), `cacheRead`, `cacheWrite` |

Unknown fields are errors, so a typo does not go unnoticed. Unlike Pi,
`headers`, `compat`, `modelOverrides` and `!command` keys are not supported,
and an entry for a built-in model overrides it field by field.

## Feature Flags

- `openai` (default) - OpenAI API support
- `claude` (default) - Claude (Anthropic) API support
- `image` (default) - Image support in messages
- `chat-completions-server` (default) - Chat Completions Listener / Reply and the `/v1` endpoint

## Structured Output

To make a reply follow a JSON Schema, set the provider's own request key in
the module's `options` config. The reply's content is then the JSON text.

| Module | Provider | `options` |
| ------ | -------- | --------- |
| Chat | OpenAI | `{"response_format": {"type": "json_schema", "json_schema": {"name": "answer", "strict": true, "schema": {...}}}}` |
| Responses | OpenAI | `{"text": {"format": {"type": "json_schema", "name": "answer", "strict": true, "schema": {...}}}}` |
| Chat | Claude | `{"output_config": {"format": {"type": "json_schema", "schema": {...}}}}` |

Both providers require `"additionalProperties": false` on every object of the
schema, and OpenAI's strict mode also requires every property to be listed in
`required`.

The keys are provider-specific, so change `options` together with `model`
when it moves to another provider. Chat drops the option keys it does not
know for Claude (such as `response_format`), which leaves the reply
unconstrained without an error.

## ResponsesModule (Responses API)

The ResponsesModule uses OpenAI's new Responses API, which provides:

- Server-side conversation state via `previous_response_id`. The module saves the id of its last response, so the conversation goes on after the patch is stopped and started and, in a workspace, after the application restarts; the `reset` port and a change of provider start a new one
- Semantic streaming events
- Better performance with reasoning models (GPT-5, etc.)

### Configuration

| Config | Default | Description |
| ------ | ------- | ----------- |
| model | openai/gpt-6.1-terra | Model name |
| stream | false | Enable streaming |
| use_conversation_state | false | Use server-side conversation state |
| tools | - | Tool patterns (regex, newline-separated) |
| options | - | Additional request options (JSON) |

### Ports

- **Input**: `message` (Message/array), `reset` (reset conversation state)
- **Output**: `message` (assistant response), `response` (raw API response)

## Serving a patch to a chat UI (Chat Completions endpoint)

A patch can be the engine behind a chat UI: anything that takes an OpenAI-compatible
endpoint can talk to it. `Chat Completions Listener` publishes the patch as a model, and
`Chat Completions Reply` returns the response.

```text
Chat Completions Listener.messages → Chat.message
Chat.message → Chat Completions Reply.message
Chat.err     → Chat Completions Reply.message
```

Set the Listener's `model` to the name the UI should show, turn `stream` on in `Chat`,
and add whatever the patch needs in between (a system message, tools, retrieval). The
`err` connection turns a failed request into an error response; without it the request
waits until the client gives up.

The endpoint is served by the application's HTTP server: `ma serve --listen <addr:port>`,
or the desktop app with Settings → MCP Server enabled. Point the client at
`http://<host>:<port>/v1` and use the server's bearer token as the API key (`MA_TOKEN`
for `ma`, the token shown in the settings for the desktop app).

```bash
curl http://127.0.0.1:8080/v1/chat/completions \
    -H "Authorization: Bearer $MA_TOKEN" -H "Content-Type: application/json" \
    -d '{"model": "my-patch", "stream": true, "messages": [{"role": "user", "content": "Hello"}]}'
```

- `GET /v1/models` lists the models of the running Listeners; `POST /v1/chat/completions`
  answers as one completion or, with `stream: true`, as server-sent events.
- The client keeps the conversation and sends all of it with every request, so the patch
  needs no `Messages` module.
- Of a request, `model`, `messages`, `stream` and `stream_options.include_usage` are
  read. Sampling parameters and tools are set on the modules of the patch. Images are
  accepted as `data:` URLs.
- The response is the text of the assistant messages; thinking is not sent. A message
  that calls tools keeps the response open, and the message after the tool results ends it.
- A client that disconnects cancels its request in the patch.
- Requests for one model are answered one after another: a module takes one value at a
  time, so a request waits while `Chat` answers the one before it.
- The key is the one that guards `/mcp`: a client that holds it can also edit patches.
  Give it only to a chat UI you trust with that.
- Connections from `messages` must not lead into a frame that reads a key.

## License

Apache-2.0
