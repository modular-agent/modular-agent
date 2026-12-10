# CLAUDE.md

See root CLAUDE.md for common module development patterns.

## Overview

LLM integration library providing completion, chat, and embeddings modules for OpenAI and Claude (Anthropic).

## Modules

| Module | Purpose |
| ------ | ------- |
| doc.rs | Text processing (NFKC normalization, chunking by chars/tokens) |
| message.rs | Message accumulation and formatting |
| capabilities.rs | Model capability registry (context window / max tokens / thinking levels / cost; models.json > built-in table > defaults) |
| models_config.rs | `models.json` (Pi format): providers, endpoints, API keys, per-model entries; two files, read once per process |
| chat.rs | Chat modules (OpenAI, Claude) |
| chat_completions.rs | Chat Completions Listener / Reply and the `/v1` routes: a patch served as an OpenAI-compatible model |
| claude_client.rs | Claude (Anthropic) Messages API client |
| completion.rs | Text completion modules |
| embeddings.rs | Embeddings modules |
| responses.rs | OpenAI Responses API integration |
| provider.rs | Model prefix routing (`openai/`, `claude/`, custom providers), client key |
| openai_client.rs | OpenAI API client wrapper |

## Features

- `image` (default) - Image support in messages
- `openai` (default) - OpenAI modules
- `claude` (default) - Claude (Anthropic) modules
- `chat-completions-server` (default) - Chat Completions Listener / Reply and their `/v1` routes (axum, core's `http`)

## Modules

| Module | Category | Purpose |
| ----- | -------- | ------- |
| ChatModule | LLM | Chat with streaming, tools (OpenAI/Claude) |
| ResponsesModule | LLM | OpenAI Responses API with conversation state |
| CompletionModule | LLM | Legacy text completion (explicit model required) |
| EmbeddingsModule | LLM | Vector embeddings (OpenAI) |
| ChatCompletionsListenerModule | LLM/Server | Publish the patch as a model of the Chat Completions endpoint; emits each request's messages |
| ChatCompletionsReplyModule | LLM/Server | Return an assistant message or an error to the request of its flow |
| NFKCModule | LLM/Doc | Unicode normalization |
| SplitTextModule | LLM/Doc | Character-based chunking |
| SplitTextByTokensModule | LLM/Doc | Token-based chunking |
| UserMessageModule | LLM/Message | Append user message |
| AssistantMessageModule | LLM/Message | Append assistant message |
| SystemMessageModule | LLM/Message | Prepend system message |
| PreambleModule | LLM/Message | Add preamble once |
| MessagesModule | LLM/Message | Conversation history in a `SavedJournal<SessionEntry>` field (`history`), so core decides where it is kept: one per node and instance, and the instance key is what tells conversations apart; emits a prompt-ready window on user/tool arrivals, bounded by `max_context_tokens`/`max_messages`/`max_message_tokens`; `summarize_model` folds history that left the window into a rolling LLM summary; history outside the window is released (dropped by the memory store, kept in the file, which is only ever appended to); `reset` rotates the journal; `retract` appends a `SessionEntry::Retraction` that takes back the finished response to the latest user message and re-emits the window (a no-op while a response is being made) |
| MessageHistoryModule | LLM/Message | Emit the whole conversation of the Messages module named by `node_id`, read from the store (`ModularAgent::read_saved_journal`) for its own instance: released entries included where the store keeps them, retracted ones left out |
| MessagesForPromptModule | LLM/Message | Trim a session-less message stream to a max_tokens/max_size budget |

## Default models

Chat defaults to `openai/gpt-6-luna`, Responses to `openai/gpt-6.1-terra`, and
Embeddings to `openai/text-embedding-3-small`. Completion has no default and
requires an explicit model for a server supporting legacy `/completions`.
Saved patches retain their explicit models.

Chat supplies `reasoning_effort: "none"` for Luna tool requests only at the
official OpenAI base URL, after merging options and applying thinking config.
An explicit incompatible effort is an error. Never apply this service-specific
rule to LM Studio or other compatible endpoints, even under the `openai` ID.

## models.json (connection settings)

All provider connection settings live in `models.json` (user-facing format in
README.md). There are no global configs and no implicit environment
variables: the environment is read only where `apiKey` says `${VAR}`
(expanded by core's `expand_vars`, the same syntax as workspace settings).

- **Loading** (`models_config.rs`): `models.json` in the user's config
  directory (core's `user_config_dir()`: `~/.modular_agent`, or `MA_CONFIG_DIR`),
  then `.modular_agent/models.json` in the working directory (hosts make the
  workspace their cwd; llm is ma-config-selectable, so app code cannot call
  into it) unless that is the same file, as it is in the home directory.
  Provider-level replacement, local wins. JSONC: `strip_jsonc` blanks comments and trailing
  commas in place (byte positions kept, so serde_json errors point into the
  file); `models.json.sample` is the commented template, and a test loads it
  both as shipped and uncommented. Read once on first use (`LazyLock`) and kept for
  the process; edits need a restart. Any invalid file makes `current()` an error, and
  `ModelIdentifier::parse` fails for *every* provider — never fall back to the
  default endpoints, a broken edit would silently reroute requests.
- **Routing**: `ModelIdentifier { provider: ProviderKind, model_name, config:
  Arc<Provider> }`. `ProviderKind` is the API spoken; custom providers pick it
  with `api` (`openai-completions` / `anthropic-messages`).
- **Clients**: `openai_client::get_client` / `claude_client::get_client` take
  the `ModularAgent` and a `&Provider` and return a `Resource` of the client
  core holds for the provider's connection settings (`ClientKey`: base URL and
  expanded API key), so modules share connections. A client outlives its last
  user by `CLIENT_IDLE` (60 s), so a module created per call reuses it. An absent
  key sends no auth header. ResponsesModule drops `previous_response_id` when
  the provider changes, since response IDs are server-local.
- **Tests** never read the user's files: under `cfg(test)` `current()` returns
  the built-ins plus `test_support::register_test_provider` entries (unique ID
  per test; the registry is process-global). Capability tests build
  `ModelIdentifier` directly from `test_support::config_from_json` (bypassing
  `parse`'s feature check, so they run in every feature combination); routing
  tests use `ModelIdentifier::parse_with`.

## Chat Completions endpoint

`chat_completions.rs` serves a patch as an OpenAI-compatible model, so a chat UI that
takes an OpenAI endpoint can use the patch as its engine. The client keeps the
conversation and sends all of it with every request; `Messages` is not involved.

- **Routes**: `GET /v1/models` and `POST /v1/chat/completions`, registered with core's
  `HttpRoutes`. The hosts serve them next to `/mcp`, behind the same bearer token and
  `Host` check, so a client holding the key can call `/mcp` as well.
- **State**: one `Server` per `ModularAgent` (`ma.resource`): the published models
  (name → Listener's module id) and the requests under way (flow id → sender).
- **Request**: converted to `Message`s and sent out of the Listener's `messages` port
  with `send_module_out`, in a new flow that carries a cancel token. No instance key is
  set, so `messages` must not lead into a frame that asks for one.
- **Reply**: the Reply module looks the request up by `ctx.id()`. A streaming
  assistant message is sent as what it adds to the one before (by message id), a
  finished one that calls tools keeps the response open, and the first finished one
  without tool calls ends it (the rule `Messages.retract` uses). `Value::Error` — from
  `Chat`'s `err` port — and a final `stop_reason` of `error` / `aborted` end it with an
  error: HTTP 500 before the first chunk, an `error` event after it.
- **Ending early**: a client that disconnects drops the request's guard, which cancels
  the flow; stopping the Listener drops its requests' senders; the host's shutdown token
  ends the open responses. There is no server-side timeout. Requests for one model
  queue at the first module that holds a value for the length of a response (`Chat`).
- **Not read**: `tools`, sampling parameters and every other request field but `model`,
  `messages`, `stream` and `stream_options.include_usage`. Thinking is not sent. Images
  are accepted as `data:` URLs only.
- **Tests**: `tests/chat_completions.rs` drives the Router a host serves
  (`http_router`) with `tower::ServiceExt::oneshot`, a stand-in for `Chat` in between.

## Model Capabilities

`capabilities.rs` resolves per-model metadata from three layers: the model's
`models.json` entry (exact ID, within its provider) > built-in static table
(prefix match; built-in providers only) > conservative defaults (8192). The
chat / responses / completion modules use it to pick each model's `max_tokens`
default and to clamp user-configured values to the model limit.

Thinking levels follow Pi's vocabulary minus "off" (`minimal` … `max`).
`reasoning: true` adds the API's defaults (minimal–high; OpenAI with the level
name as `reasoning_effort`, Claude with no parameter), then
`thinkingLevelMap` sets (string) or removes (`null`) individual levels.

## Build Commands

```bash
cargo build                        # Default features (openai, claude, image)
cargo build --all-features         # All features
cargo build --features="openai"    # OpenAI only
cargo build --features="claude"    # Claude only
cargo test --all-features          # Run tests
```

## Message Type Structure

```rust
Message {
    id: Option<String>,
    role: String,           // "user", "assistant", "system", "tool"
    content: String,
    thinking: Option<String>,
    tool_calls: Option<Vector<ToolCall>>,
    image: Option<PhotonImage>,  // feature-gated
}
```

## ResponsesModule (Responses API)

OpenAI Responses API を使用するModule。Chat Completions APIとの違い:
- サーバーサイド会話状態管理 (`previous_response_id`)
- セマンティックなストリーミングイベント
- 推論モデル(GPT-5等)でのパフォーマンス向上

最後の応答 id と、それを発行したプロバイダーは `Saved` フィールド (`last_response`) に持つ。
パッチを止めて動かしても、ワークスペースではアプリを再起動しても会話が続く。消えるのは
`reset` ポートとプロバイダーの変更だけ。

### Ports

| Port | Direction | Purpose |
| ---- | --------- | ------- |
| message | input | Message or array of messages |
| reset | input | Reset conversation state (any value) |
| message | output | Assistant's response message |
| response | output | Raw API response |

### Configuration

| Config | Type | Default | Description |
| ------ | ---- | ------- | ----------- |
| model | string | openai/gpt-6.1-terra | Model name |
| stream | boolean | false | Enable streaming |
| use_conversation_state | boolean | false | Use server-side conversation state |
| tools | text | - | Tool patterns (regex, newline-separated) |
| options | object | - | Additional request options (JSON) |
| max_tokens | integer | 0 | Max output tokens (0: API default). Maps to `max_output_tokens` |
| temperature | number | -1 | Sampling temperature (-1: API default, 0.0-2.0) |
| top_p | number | -1 | Nucleus sampling (-1: API default, 0.0-1.0) |

### Future: Built-in Tools

将来的にビルトインツールをサポート予定 (web_search, file_search, code_interpreter)。
現在は `options` configでJSON形式で指定可能:
```json
{
  "tools": [
    { "type": "web_search" },
    { "type": "code_interpreter" }
  ]
}
```

## Model Prefix Format

All LLM modules use a `provider/model-name` prefix to route to the correct provider:

| Prefix | Provider | Example |
| ------ | -------- | ------- |
| `openai/` | OpenAI | `openai/gpt-6.1-terra` |
| `claude/` | Claude (Anthropic) | `claude/claude-sonnet-4-5-20250514` |
| `<id>/` | Custom provider from `models.json` | `lmstudio/qwen3-30b-a3b` |

Provider prefix is mandatory. Model names without a prefix will produce an error.

## Common LLM Configs (detail)

ChatModule, CompletionModule, ResponsesModule share these configs (`detail = true`, sidebar only):

| Config | Type | Default | Description |
| ------ | ---- | ------- | ----------- |
| max_tokens | integer | 0 | Max output tokens. 0 = use API default. Provider mapping: `max_tokens` (OpenAI Chat, Claude), `max_output_tokens` (OpenAI Responses) |
| temperature | number | -1 | Sampling temperature. -1 = use API default. Valid range: 0.0-2.0 |
| top_p | number | -1 | Nucleus sampling. -1 = use API default. Valid range: 0.0-1.0 |

Priority: These configs override values set in `options` JSON. Sentinel values (-1, 0) mean "not set".

## Claude Integration

ChatModule supports Claude (Anthropic) Messages API via the `claude` feature flag.

- Uses `reqwest` + `eventsource-stream` for direct HTTP/SSE communication
- Supports streaming and non-streaming modes
- Supports tool use (function calling)
- Supports extended thinking via options: `{"thinking": {"type": "enabled", "budget_tokens": 10000}}`
- Supports structured output via options: `{"output_config": {"format": {"type": "json_schema", "schema": {...}}}}`; the `effort` that `thinking_level` sets is written into the same `output_config`
- `claude_client::merge_options` reads the merged request back into `ClaudeRequest`, so option keys the struct does not model are dropped
- Default `max_tokens`: registry-resolved model cap for streaming requests; 8192 for non-streaming requests and registry-unknown models (overridable via `max_tokens` config — clamped to the known model limit — or options)
- CompletionModule and EmbeddingsModule return errors for Claude (unsupported by Anthropic API)

## Key Dependencies

- `reqwest` (0.13) - HTTP client for both providers (OpenAI, Claude); no provider SDK crates
- `eventsource-stream` (0.2) - SSE streaming (openai, claude features)
- `futures` - Stream combinators (openai, claude features)
- `tokenizers` (0.23) - Hugging Face tokenizers
- `text-splitter` (0.33) - Text chunking
