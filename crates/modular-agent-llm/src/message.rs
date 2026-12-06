use std::sync::Arc;

use im::{Vector, vector};
use modular_agent_core::{
    AsModule, ContentBlock, Error, InMemorySessionStore, InstanceId, InstanceLifetime,
    JsonlSessionStore, Message, MessageContent, ModularAgent, Module, ModuleContext, ModuleData,
    ModuleOutput, ModuleSpec, Result, SessionEntry, SessionMeta, SessionStore, Value, async_trait,
    build_context_with_ids, estimate_message_tokens, modular_agent,
};

use crate::provider::ModelIdentifier;
use crate::retry::RetryPolicy;
use crate::summarize::{
    SUMMARY_RETRY_BASE_DELAY_MS, SUMMARY_TIMEOUT_SECS, build_summary_prompt, summarize,
};

const CATEGORY: &str = "LLM/Message";

const PORT_MESSAGE: &str = "message";
const PORT_MESSAGES: &str = "messages";
const PORT_RESET: &str = "reset";
const PORT_SESSION_ID: &str = "session_id";

const CONFIG_MAX_CONTEXT_TOKENS: &str = "max_context_tokens";
const CONFIG_MAX_MESSAGES: &str = "max_messages";
const CONFIG_MAX_MESSAGE_TOKENS: &str = "max_message_tokens";
const CONFIG_MAX_SIZE: &str = "max_size";
const CONFIG_MAX_TOKENS: &str = "max_tokens";
const CONFIG_MESSAGE: &str = "message";
const CONFIG_PREAMBLE: &str = "preamble";
const CONFIG_SESSION_DIR: &str = "session_dir";
const CONFIG_SESSION_ID: &str = "session_id";
const CONFIG_SUMMARIZE_MODEL: &str = "summarize_model";
const CONFIG_SUMMARY_MAX_TOKENS: &str = "summary_max_tokens";

/// Old patches stored the history in a hidden `messages` config;
/// `reconcile_spec()` renames it to `_messages` for lazy migration.
const STALE_CONFIG_MESSAGES: &str = "_messages";

/// Marker inserted where middle-trimming removed text.
const TRIM_MARKER: &str = "\n[...]\n";

/// Minimum bytes of text kept on each side of the marker, so trimming never
/// empties a message even when the budget says it should.
const TRIM_FLOOR_BYTES: usize = 16;

// Assistant Message Module
#[modular_agent(
    title="Assistant Message",
    category=CATEGORY,
    inputs=[PORT_MESSAGES],
    outputs=[PORT_MESSAGES],
    text_config(name=CONFIG_MESSAGE),
    hint(width = 2, height = 1),
)]
pub struct AssistantMessageModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for AssistantMessageModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let message = self.configs()?.get_string(CONFIG_MESSAGE)?;
        let message = Message::assistant(message);
        let messages = append_message(value, message);
        self.output(ctx, PORT_MESSAGES, messages).await?;
        Ok(())
    }
}

/// Add a system message to the messages.
///
/// The system message is always prepended to the messages.
#[modular_agent(
    title="System Message",
    category=CATEGORY,
    inputs=[PORT_MESSAGES],
    outputs=[PORT_MESSAGES],
    text_config(name=CONFIG_MESSAGE),
    hint(width = 2, height = 1),
)]
pub struct SystemMessageModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SystemMessageModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let message = self.configs()?.get_string(CONFIG_MESSAGE)?;
        let message = Message::system(message);
        let messages = prepend_message(value, message);
        self.output(ctx, PORT_MESSAGES, messages).await?;
        Ok(())
    }
}

// User Message Module
#[modular_agent(
    title="User Message",
    category=CATEGORY,
    inputs=[PORT_MESSAGES],
    outputs=[PORT_MESSAGES],
    text_config(name=CONFIG_MESSAGE),
    hint(width = 2, height = 1),
)]
pub struct UserMessageModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for UserMessageModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let message = self.configs()?.get_string(CONFIG_MESSAGE)?;
        let message = Message::user(message);
        let messages = append_message(value, message);
        self.output(ctx, PORT_MESSAGES, messages).await?;
        Ok(())
    }
}

fn append_message(value: Value, message: Message) -> Value {
    #[cfg(feature = "image")]
    if let Value::Image(img) = &value {
        let message = message.with_image(img.clone());
        return Value::array(vector![message.into()]);
    }

    let Some(value) = value.to_message_value() else {
        return message.into();
    };

    if value.is_array() {
        let mut arr = value.into_array().unwrap_or_default();
        arr.push_back(message.into());
        return Value::array(arr);
    }

    Value::array(vector![value, message.into()])
}

fn prepend_message(value: Value, message: Message) -> Value {
    let Some(value) = value.to_message_value() else {
        return message.into();
    };

    if value.is_array() {
        let mut arr = value.into_array().unwrap_or_default();
        arr.push_front(message.into());
        return Value::array(arr);
    }

    Value::array(vector![message.into(), value])
}

/// Prepend a preamble message to the first input message.
///
//// The preamble message is added only once.
#[modular_agent(
    title="Preamble",
    category=CATEGORY,
    inputs=[PORT_MESSAGE, PORT_RESET],
    outputs=[PORT_MESSAGES],
    object_config(name=CONFIG_PREAMBLE),
    hint(width = 2, height = 2),
)]
pub struct PreambleModule {
    data: ModuleData,
    preamble: Option<Vector<Value>>,
    prepended: bool,
}

#[async_trait]
impl AsModule for PreambleModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let preamble = spec
            .configs
            .as_ref()
            .map(|c| c.get(CONFIG_PREAMBLE))
            .transpose()?
            .and_then(|v| v.to_message_value());
        let preamble = match preamble {
            None => None,
            Some(preamble) => {
                if preamble.is_array() {
                    Some(preamble.into_array().unwrap_or_default())
                } else {
                    Some(vector![preamble])
                }
            }
        };
        let data = ModuleData::new(ma, id, spec);
        Ok(Self {
            data,
            preamble,
            prepended: false,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let preamble = self.configs()?.get(CONFIG_PREAMBLE)?.to_message_value();
        self.preamble = match preamble {
            None => None,
            Some(preamble) => {
                if preamble.is_array() {
                    Some(preamble.into_array().unwrap_or_default())
                } else {
                    Some(vector![preamble])
                }
            }
        };
        Ok(())
    }

    async fn start(&mut self) -> Result<()> {
        self.prepended = false;
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        if port == PORT_RESET {
            self.prepended = false;
            return Ok(());
        }

        let Some(message) = value.to_message() else {
            return Err(Error::InvalidValue(
                "Input value is not a Message".to_string(),
            ));
        };

        if self.prepended {
            return self
                .output(ctx, PORT_MESSAGES, Value::array(vector![message.into()]))
                .await;
        }

        self.prepended = true;

        let Some(preamble) = &self.preamble else {
            return self
                .output(ctx, PORT_MESSAGES, Value::array(vector![message.into()]))
                .await;
        };

        let mut messages = preamble.clone();
        messages.push_back(message.into());
        self.output(ctx, PORT_MESSAGES, Value::array(messages))
            .await?;

        Ok(())
    }
}

/// The active session of a Messages module and the in-memory cache used to
/// build the emitted context.
#[derive(Default)]
struct SessionState {
    /// Session the module appends to, resolved in `start()`.
    session_id: Option<String>,

    /// In-memory cache of the session's entries, replayed in `start()`.
    entries: Vec<SessionEntry>,
}

impl SessionState {
    fn session_id(&self) -> Result<&str> {
        self.session_id
            .as_deref()
            .ok_or_else(|| Error::Other("Session is not initialized".to_string()))
    }
}

/// Resolve the session to append to: create a fresh one when no id is
/// configured, otherwise load the configured session.
async fn resolve_session(
    store: &Arc<dyn SessionStore>,
    configured_id: String,
) -> Result<(String, Vec<SessionEntry>)> {
    if configured_id.is_empty() {
        let id = store.create(SessionMeta::new()).await?;
        return Ok((id, Vec::new()));
    }
    match store.load(&configured_id).await {
        Ok(entries) => Ok((configured_id, entries)),
        Err(load_err) => {
            // The configured id may point at a session this store has never
            // seen (e.g. an in-memory store after a process restart).
            // Recreate it as an empty session; if even that fails, the load
            // error was real and wins.
            let meta = SessionMeta {
                id: configured_id.clone(),
                ..SessionMeta::new()
            };
            if store.create(meta).await.is_err() {
                return Err(load_err);
            }
            Ok((configured_id, Vec::new()))
        }
    }
}

/// Write an issued session id back to the config and push it to the UI;
/// `set_config` alone emits no event.
fn publish_session_id(module: &mut MessagesModule, id: &str) -> Result<()> {
    module.set_config(CONFIG_SESSION_ID.to_string(), Value::string(id))?;
    module.emit_config_updated(CONFIG_SESSION_ID, Value::string(id));
    Ok(())
}

fn configured_session_id(module: &MessagesModule) -> Result<String> {
    // `session_id` can be wire-driven, so it may hold any value; reading a
    // non-string as "" would silently start a new session on every input.
    module
        .configs()?
        .get_string(CONFIG_SESSION_ID)
        .map_err(|_| Error::InvalidConfig("session_id must be a string".to_string()))
}

/// The session a copy made for `instance` starts with, given the id it was
/// copied with: the one its primary module had when the instance was made.
/// A persistent instance is named after its key, so the same key resumes
/// its session after a restart. The value of a scoped instance is a counter
/// that the next run hands to another instance, so it gets the empty id,
/// which issues a new session.
fn instance_session_id(base: &str, instance: &InstanceId) -> String {
    match instance.lifetime {
        InstanceLifetime::Persistent => format!("{base}@{}", encode_key(&instance.value)),
        InstanceLifetime::Scoped => String::new(),
    }
}

/// Percent-encode an instance key for use in a session id. The key comes
/// from outside the patch (e.g. a chat thread id) and the id names a file;
/// rejecting it as `activate_session` does would fail the copy's `start()`
/// and discard every value sent to the instance.
fn encode_key(key: &str) -> String {
    let mut encoded = String::with_capacity(key.len());
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Name of the context variable that tags a flow with the session its window
/// was emitted from. The module id keeps two Messages modules on one flow
/// from reading each other's tag.
fn session_var(module: &MessagesModule) -> String {
    format!("{CONFIG_SESSION_ID}:{}", module.id())
}

/// `ctx` tagged with the active session, for emitting on `messages`: inputs
/// that come back on the flow — the assistant reply, tool results — then go
/// to this session even when `session_id` has moved on meanwhile.
fn tag_session(module: &MessagesModule, ctx: &ModuleContext) -> Result<ModuleContext> {
    let id = module.state.session_id()?;
    Ok(ctx.with_var(session_var(module), Value::string(id)))
}

/// The session an input belongs to: the one its flow was tagged with by
/// [`tag_session`], otherwise the configured one.
fn target_session_id(module: &MessagesModule, ctx: &ModuleContext) -> Result<String> {
    match ctx.get_var(&session_var(module)).and_then(|v| v.as_str()) {
        Some(id) => Ok(id.to_string()),
        None => configured_session_id(module),
    }
}

/// Make `id` the active session unless it already is: load it from the
/// store, or create it when the store has not seen it. An empty id issues a
/// new session and writes it back to the config.
async fn activate_session(
    module: &mut MessagesModule,
    store: &Arc<dyn SessionStore>,
    id: String,
) -> Result<()> {
    if !id.is_empty() && module.state.session_id.as_deref() == Some(id.as_str()) {
        return Ok(());
    }
    // The id names the session file and can come from outside the patch
    // (e.g. a chat thread id wired to the config); `:` would address an
    // NTFS alternate data stream.
    if id.contains(['/', '\\', ':']) {
        return Err(Error::InvalidConfig(format!(
            "session_id must not contain '/', '\\' or ':': {id}"
        )));
    }
    let issued_new = id.is_empty();
    let (session_id, entries) = resolve_session(store, id).await?;
    if issued_new {
        publish_session_id(module, &session_id)?;
    }
    module.state.session_id = Some(session_id);
    module.state.entries = entries;
    Ok(())
}

/// Convert an input value into a batch of message values, or `None` when the
/// input is empty and there is nothing to append.
fn to_message_batch(value: Value) -> Result<Option<Vector<Value>>> {
    let message = value
        .to_message_value()
        .ok_or_else(|| Error::InvalidValue("Input contains non-Message values".to_string()))?;
    let messages = if message.is_array() {
        message.into_array().unwrap_or_default()
    } else {
        vector![message]
    };
    Ok((!messages.is_empty()).then_some(messages))
}

/// Append a batch of messages to the session. Only finalized messages reach
/// the store; streaming partials are skipped entirely. With
/// `max_message_tokens` > 0, each non-system message is middle-trimmed to
/// that budget before it is stored.
async fn append_messages(
    store: &Arc<dyn SessionStore>,
    state: &mut SessionState,
    messages: &[Message],
    max_message_tokens: i64,
) -> Result<()> {
    let session_id = state.session_id()?.to_string();
    for message in messages {
        if message.streaming {
            continue;
        }
        let message = if max_message_tokens > 0 && message.role != "system" {
            middle_trim(message, max_message_tokens as u64).unwrap_or_else(|| message.clone())
        } else {
            message.clone()
        };
        let entry = SessionEntry::message(message);
        store.append(&session_id, entry.clone()).await?;
        state.entries.push(entry);
    }
    Ok(())
}

/// `process()` body of the Messages module: `reset` swaps in a new
/// session; any other input first activates the session it belongs to, then
/// a unit input re-emits the current window, and anything else is appended
/// as messages — emitting the context window only when the arriving message
/// is a user message or tool result.
async fn process_session_input(
    module: &mut MessagesModule,
    ctx: ModuleContext,
    port: String,
    value: Value,
) -> Result<()> {
    let store = module.store()?;
    if port == PORT_RESET {
        let id = store.create(SessionMeta::new()).await?;
        publish_session_id(module, &id)?;
        let state = &mut module.state;
        state.session_id = Some(id.clone());
        state.entries.clear();
        // Publish the switch before the (ambiguous) empty context so
        // downstream modules can tell a reset from an empty session.
        module
            .output(ctx.clone(), PORT_SESSION_ID, Value::string(id))
            .await?;
        let out_ctx = tag_session(module, &ctx)?;
        module
            .output(out_ctx, PORT_MESSAGES, Value::array_default())
            .await?;
        return Ok(());
    }

    let target = target_session_id(module, &ctx)?;
    activate_session(module, &store, target).await?;

    if value.is_unit() {
        // Re-emit without appending; read-only, so nothing is pruned.
        return emit_window(module, ctx, false).await;
    }

    let Some(in_values) = to_message_batch(value)? else {
        return Ok(());
    };
    let mut in_messages: Vec<Message> = Vec::with_capacity(in_values.len());
    for value in &in_values {
        let message = value
            .as_message()
            .ok_or_else(|| Error::InvalidValue("Input contains non-Message values".to_string()))?;
        in_messages.push(message.clone());
    }

    let configs = module.configs()?;
    let max_message_tokens = configs.get_integer_or_default(CONFIG_MAX_MESSAGE_TOKENS);
    let max_context_tokens = configs.get_integer_or_default(CONFIG_MAX_CONTEXT_TOKENS);
    let summarize_model = configs.get_string_or_default(CONFIG_SUMMARIZE_MODEL);

    // The arriving message — the batch's last non-streaming one — decides
    // whether the window is emitted: only a user message or tool result
    // gives a downstream Chat module something to respond to.
    let trigger = in_messages
        .iter()
        .rposition(|m| !m.streaming)
        .map(|i| (i, in_messages[i].role.clone()));

    if let Some((anchor_index, role)) = &trigger
        && role == "user"
    {
        // Append everything before the anchor first, so the anchor's budget
        // trim sees the system message even when it arrived in this batch.
        let (head, tail) = in_messages.split_at(*anchor_index);
        append_messages(&store, &mut module.state, head, max_message_tokens).await?;
        let mut anchor = tail[0].clone();
        if max_message_tokens > 0
            && let Some(trimmed) = middle_trim(&anchor, max_message_tokens as u64)
        {
            anchor = trimmed;
        }
        if max_context_tokens > 0 {
            // The minimal window is the pinned system message — plus the
            // pinned summary when summarization is on — plus this user
            // message; trim the user so at least that much fits.
            let (context_ids, context): (Vec<Option<String>>, Vec<Message>) =
                build_context_with_ids(&module.state.entries)
                    .into_iter()
                    .unzip();
            let system_tokens = context
                .iter()
                .rev()
                .find(|m| m.role == "system")
                .map(estimate_message_tokens)
                .unwrap_or(0);
            let summarize_enabled =
                !summarize_model.is_empty() && ModelIdentifier::parse(&summarize_model).is_ok();
            let summary_tokens =
                if summarize_enabled && context_ids.first().is_some_and(|id| id.is_none()) {
                    estimate_message_tokens(&context[0])
                } else {
                    0
                };
            let budget = (max_context_tokens as u64).saturating_sub(system_tokens + summary_tokens);
            if let Some(trimmed) = middle_trim(&anchor, budget) {
                anchor = trimmed;
            }
        }
        append_messages(&store, &mut module.state, &[anchor], 0).await?;
    } else {
        append_messages(&store, &mut module.state, &in_messages, max_message_tokens).await?;
    }

    match trigger.as_ref().map(|(_, role)| role.as_str()) {
        Some("user") | Some("tool") => emit_window(module, ctx, true).await,
        _ => Ok(()),
    }
}

/// The context window selected by [`select_window`]: indices into the built
/// context of the first kept non-system message and of the pinned system
/// message, plus whether the injected summary head is pinned.
struct Window {
    cut: usize,
    pinned_system: Option<usize>,
    pinned_summary: bool,
}

/// Selects the emitted window over a built context.
///
/// Returns `None` when nothing should be emitted: the context is empty,
/// does not end with a user message or tool result, or ends with a tool
/// result but holds no user message to head the window.
///
/// The last system message is pinned (hoisted to the front of the output);
/// other system messages are excluded. The minimal window — the latest user
/// message through the tail — is selected unconditionally; earlier
/// user-headed groups are then added newest-first while the budgets hold.
/// A group runs from a user message up to the next user message, so an
/// in-flight assistant/tool exchange is never split. Budgets of 0 or less
/// are inactive.
///
/// With `pin_summary_head` set the caller vouches that `context[0]` is the
/// summary injected by `build_context`; it is pinned like the system
/// message — always emitted, its tokens counted against the budgets, never
/// part of a prunable group — so a rolling summary cannot evict itself.
fn select_window(
    context: &[Message],
    max_context_tokens: i64,
    max_messages: i64,
    pin_summary_head: bool,
) -> Option<Window> {
    let last = context.last()?;
    if last.role != "user" && last.role != "tool" {
        return None;
    }
    let anchor = context.iter().rposition(|m| m.role == "user")?;
    let pinned_system = context.iter().rposition(|m| m.role == "system");

    let use_tokens = max_context_tokens > 0;
    let use_count = max_messages > 0;

    let mut total_tokens: u64 = pinned_system
        .map(|i| estimate_message_tokens(&context[i]))
        .unwrap_or(0);
    let mut total_count = pinned_system.is_some() as u64;
    // With anchor == 0 the summary head *is* the anchor and the loop below
    // counts it; adding it here too would double-count.
    if pin_summary_head && anchor > 0 {
        total_tokens += estimate_message_tokens(&context[0]);
        total_count += 1;
    }
    for message in &context[anchor..] {
        if message.role == "system" {
            continue;
        }
        total_tokens += estimate_message_tokens(message);
        total_count += 1;
    }

    let mut cut = anchor;
    let mut pending_tokens: u64 = 0;
    let mut pending_count: u64 = 0;
    let floor = usize::from(pin_summary_head);
    for i in (floor..anchor).rev() {
        let message = &context[i];
        if message.role == "system" {
            continue;
        }
        pending_tokens += estimate_message_tokens(message);
        pending_count += 1;
        if message.role == "user" {
            let fits_tokens =
                !use_tokens || total_tokens + pending_tokens <= max_context_tokens as u64;
            let fits_count = !use_count || total_count + pending_count <= max_messages as u64;
            if !(fits_tokens && fits_count) {
                break;
            }
            total_tokens += pending_tokens;
            total_count += pending_count;
            pending_tokens = 0;
            pending_count = 0;
            cut = i;
        }
    }

    if pin_summary_head {
        // The pinned head is emitted separately; `cut` must not reach it
        // even when the anchor itself sits at index 0.
        cut = cut.max(1);
    }

    Some(Window {
        cut,
        pinned_system,
        pinned_summary: pin_summary_head,
    })
}

/// What [`prunable_entry_ids`] resolved from the window: the removable
/// entry ids and the entry id of the first kept context message.
struct Prunable {
    ids: Vec<String>,
    first_kept_entry_id: Option<String>,
}

/// Entry ids that fell out of the window and can be removed from the
/// session: Message entries before the first kept one (except the pinned
/// system message's), plus compaction markers — all of them when the
/// injected summary fell out of the window, all but the latest when it is
/// kept (a pinned summary is always kept). Everything a kept marker still
/// hides lies before its first kept entry, so removal never changes what
/// [`build_context`](modular_agent_core::build_context) returns.
fn prunable_entry_ids(
    entries: &[SessionEntry],
    context_ids: &[Option<String>],
    window: &Window,
) -> Prunable {
    // Entry index of the first kept context message that has a backing
    // entry. A window holding only the injected summary keeps everything
    // (conservative, and it costs nothing: the window is recomputed at
    // every emit).
    let first_kept_entry_id = context_ids[window.cut..].iter().flatten().next().cloned();
    let cut_index = first_kept_entry_id
        .as_ref()
        .and_then(|id| entries.iter().position(|e| e.id() == id))
        .unwrap_or(0);
    let summary_kept = window.pinned_summary
        || (window.cut == 0 && context_ids.first().is_some_and(|id| id.is_none()));
    let pinned_entry_id = window.pinned_system.and_then(|i| context_ids[i].as_deref());
    let latest_marker = entries
        .iter()
        .rposition(|e| matches!(e, SessionEntry::Compaction { .. }));

    let ids = entries
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| match entry {
            SessionEntry::Compaction { id, .. } => {
                (!(summary_kept && Some(i) == latest_marker)).then(|| id.clone())
            }
            SessionEntry::Message { id, .. } => {
                (i < cut_index && pinned_entry_id != Some(id.as_str())).then(|| id.clone())
            }
        })
        .collect();

    Prunable {
        ids,
        first_kept_entry_id,
    }
}

/// Emits the current context window on `messages`, or nothing when the
/// context does not end with a user message or tool result. With `prune`
/// set and a window budget active, entries outside the window are released
/// to the store first (which drops them only if it holds the session in
/// memory), then removed from the cache, so a cancellation mid-way leaves a
/// superset that the next emit re-trims. With `summarize_model` configured,
/// the removed history is first folded into the rolling summary; the window
/// is emitted *before* the summarization request, so the downstream turn
/// never waits on it.
async fn emit_window(module: &mut MessagesModule, ctx: ModuleContext, prune: bool) -> Result<()> {
    let configs = module.configs()?;
    let max_context_tokens = configs.get_integer_or_default(CONFIG_MAX_CONTEXT_TOKENS);
    let max_messages = configs.get_integer_or_default(CONFIG_MAX_MESSAGES);
    let summary_max_tokens = configs.get_integer_or_default(CONFIG_SUMMARY_MAX_TOKENS);
    let summarize_model = configs.get_string_or_default(CONFIG_SUMMARIZE_MODEL);

    // Parsed before the window is selected: a broken model name disables
    // summarization for the whole emit, so the summary head is not pinned
    // and pruning falls back to plain deletion. Falling back *after* a
    // pinned-window prune instead would delete the latest marker's first
    // kept entry and silently orphan the marker.
    let summarize_model_id = if summarize_model.is_empty() {
        None
    } else {
        match ModelIdentifier::parse(&summarize_model) {
            Ok(id) => Some(id),
            Err(e) => {
                log::warn!("Invalid summarize_model; evicted history is not summarized: {e}");
                None
            }
        }
    };

    let (context_ids, context): (Vec<Option<String>>, Vec<Message>) =
        build_context_with_ids(&module.state.entries)
            .into_iter()
            .unzip();
    // The injected summary is the only context message without a backing
    // entry id.
    let pin_summary_head =
        summarize_model_id.is_some() && context_ids.first().is_some_and(|id| id.is_none());
    let Some(window) = select_window(&context, max_context_tokens, max_messages, pin_summary_head)
    else {
        return Ok(());
    };

    let mut out: Vector<Value> = Vector::new();
    if let Some(i) = window.pinned_system {
        out.push_back(context[i].clone().into());
    }
    if window.pinned_summary {
        out.push_back(context[0].clone().into());
    }
    for message in &context[window.cut..] {
        if message.role != "system" {
            out.push_back(message.clone().into());
        }
    }

    let out_ctx = tag_session(module, &ctx)?;
    module
        .output(out_ctx, PORT_MESSAGES, Value::array(out))
        .await?;

    if prune && (max_context_tokens > 0 || max_messages > 0) {
        let prunable = prunable_entry_ids(&module.state.entries, &context_ids, &window);
        if prunable.ids.is_empty() {
            return Ok(());
        }
        match &summarize_model_id {
            Some(model_id) => {
                summarize_and_prune(module, &ctx, prunable, model_id, summary_max_tokens).await?;
            }
            None => remove_prunable(module, &prunable.ids).await?,
        }
    }
    Ok(())
}

/// Release pruned entries to the store, then remove them from the cache.
/// A store that persists the session keeps them.
async fn remove_prunable(module: &mut MessagesModule, ids: &[String]) -> Result<()> {
    let store = module.store()?;
    let session_id = module.state.session_id()?.to_string();
    store.release_entries(&session_id, ids).await?;
    let state = &mut module.state;
    state.entries.retain(|e| !ids.iter().any(|id| id == e.id()));
    Ok(())
}

/// Fold the history that fell out of the window into the rolling summary,
/// then prune it: previous summary + newly evicted messages → new summary,
/// recorded as a compaction marker so
/// [`build_context`](modular_agent_core::build_context) injects it and the
/// session file replays it.
///
/// The summarization request runs once, with no retries — the module
/// processes inputs serially, and retrying here would stall the whole
/// conversation behind it. On failure nothing is pruned: the entries stay
/// a superset of the context (the emitted window is budgeted regardless),
/// and the next user/tool arrival triggers a fresh attempt covering the
/// kept history plus whatever was evicted since.
async fn summarize_and_prune(
    module: &mut MessagesModule,
    ctx: &ModuleContext,
    prunable: Prunable,
    model_id: &ModelIdentifier,
    summary_max_tokens: i64,
) -> Result<()> {
    // The latest marker's summary is the incremental baseline; Message
    // entries before its first kept entry are already covered by it and
    // must not be summarized twice.
    let state = &mut module.state;
    let latest_marker = state
        .entries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, e)| match e {
            SessionEntry::Compaction {
                id,
                summary,
                first_kept_id,
                ..
            } => Some((i, id.clone(), summary.clone(), first_kept_id.clone())),
            _ => None,
        });
    let (marker_id, previous_summary, boundary) = match &latest_marker {
        Some((marker_index, id, summary, first_kept_id)) => {
            let boundary = state
                .entries
                .iter()
                .position(|e| matches!(e, SessionEntry::Message { id, .. } if id == first_kept_id))
                .unwrap_or(marker_index + 1);
            (Some(id.clone()), Some(summary.clone()), boundary)
        }
        None => (None, None, 0),
    };
    let newly_evicted: Vec<Message> = state
        .entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match e {
            SessionEntry::Message { id, message, .. }
                if i >= boundary && prunable.ids.iter().any(|p| p == id) =>
            {
                Some(message.clone())
            }
            _ => None,
        })
        .collect();

    if newly_evicted.is_empty() {
        // Only marker-hidden history and dead markers are being cleaned;
        // the summary already covers all of it.
        return remove_prunable(module, &prunable.ids).await;
    }
    let Some(first_kept_id) = prunable.first_kept_entry_id else {
        // A window holding only the injected summary keeps everything
        // (conservative, matching prunable_entry_ids' stance).
        return Ok(());
    };

    let size_hint = if summary_max_tokens > 0 {
        format!("Keep the summary under approximately {summary_max_tokens} tokens.")
    } else {
        String::new()
    };
    let prompt = build_summary_prompt(previous_summary.as_deref(), &newly_evicted, &size_hint);
    let retry = RetryPolicy::from_configs(0, SUMMARY_RETRY_BASE_DELAY_MS, SUMMARY_TIMEOUT_SECS);
    let cap =
        (summary_max_tokens > 0).then(|| u32::try_from(summary_max_tokens).unwrap_or(u32::MAX));
    let summary = match summarize(ctx, model_id, prompt, retry, cap).await {
        Ok(summary) => summary,
        Err(Error::Cancelled) => return Ok(()),
        Err(e) => {
            log::warn!("Summarizing evicted history failed; keeping it for the next attempt: {e}");
            return Ok(());
        }
    };

    // Append the new marker before removing anything: an interruption in
    // between leaves two markers, of which build_context takes the last
    // and the next prune collects the older.
    let store = module.store()?;
    let session_id = module.state.session_id()?.to_string();
    let entry = SessionEntry::compaction(summary, first_kept_id, None);
    store.append(&session_id, entry.clone()).await?;
    module.state.entries.push(entry);

    let mut removal = prunable.ids;
    if let Some(id) = marker_id
        && !removal.contains(&id)
    {
        removal.push(id);
    }
    remove_prunable(module, &removal).await
}

/// Middle-trims a message's text so its estimated tokens fit
/// `budget_tokens`: the head and tail survive and the removed middle is
/// replaced with [`TRIM_MARKER`]. Only plain text is trimmed — thinking
/// blocks and images stay intact, so a message dominated by them can still
/// exceed the budget after trimming. Returns `None` when the message
/// already fits or nothing more can be trimmed.
fn middle_trim(message: &Message, budget_tokens: u64) -> Option<Message> {
    if estimate_message_tokens(message) <= budget_tokens {
        return None;
    }

    let text_len: usize = match &message.content {
        MessageContent::Text(text) => text.len(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .map(|b| match b {
                ContentBlock::Text { text } => text.len(),
                _ => 0,
            })
            .sum(),
    };
    if text_len == 0 {
        return None;
    }

    // Whatever the untrimmable parts cost, the remaining budget goes to
    // text; the floor keeps a stub of the message even when they already
    // blow the budget on their own.
    let text_tokens = (text_len as u64).div_ceil(4);
    let other_tokens = estimate_message_tokens(message).saturating_sub(text_tokens);
    let budget_bytes = (budget_tokens.saturating_sub(other_tokens) as usize)
        .saturating_mul(4)
        .saturating_sub(TRIM_MARKER.len())
        .max(2 * TRIM_FLOOR_BYTES);
    if budget_bytes >= text_len {
        return None;
    }
    let head_budget = budget_bytes / 2;
    let tail_budget = budget_bytes - head_budget;

    let mut trimmed = message.clone();
    trimmed.content = match &message.content {
        MessageContent::Text(text) => {
            let head_end = floor_char_boundary(text, head_budget);
            let tail_start = ceil_char_boundary(text, text.len() - tail_budget);
            MessageContent::Text(format!(
                "{}{TRIM_MARKER}{}",
                &text[..head_end],
                &text[tail_start..]
            ))
        }
        MessageContent::Blocks(blocks) => MessageContent::Blocks(trim_blocks_middle(
            blocks,
            text_len,
            head_budget,
            tail_budget,
        )),
    };
    Some(trimmed)
}

/// Middle-trims the concatenated text of a block list: text before
/// `head_budget` and after `total_text_len - tail_budget` survives, the
/// marker lands at the cut, and non-text blocks pass through in place.
fn trim_blocks_middle(
    blocks: &[ContentBlock],
    total_text_len: usize,
    head_budget: usize,
    tail_budget: usize,
) -> Vec<ContentBlock> {
    let cut_start = head_budget;
    let cut_end = total_text_len - tail_budget;
    let mut out = Vec::with_capacity(blocks.len());
    let mut pos = 0usize;
    let mut marker_inserted = false;
    for block in blocks {
        let ContentBlock::Text { text } = block else {
            out.push(block.clone());
            continue;
        };
        let start = pos;
        let end = pos + text.len();
        pos = end;
        let mut kept = String::new();
        if start < cut_start {
            let head_end = floor_char_boundary(text, (cut_start - start).min(text.len()));
            kept.push_str(&text[..head_end]);
        }
        if !marker_inserted && end > cut_start {
            kept.push_str(TRIM_MARKER);
            marker_inserted = true;
        }
        if end > cut_end {
            let tail_start =
                ceil_char_boundary(text, cut_end.saturating_sub(start).min(text.len()));
            kept.push_str(&text[tail_start..]);
        }
        if !kept.is_empty() {
            out.push(ContentBlock::Text { text: kept });
        }
    }
    out
}

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while !s.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Accumulate messages in a session, kept in memory or in JSONL files.
///
/// Received messages are appended to a session (a conversation log). With
/// `session_dir` empty the history lives in memory only: it is retained
/// across module stop/start within the same process and lost when the
/// process exits. With `session_dir` set, each session is persisted as
/// `<session_dir>/<session_id>.jsonl` and survives restarts. A session file
/// is only ever appended to: it keeps the whole conversation, whatever the
/// limits below are.
///
/// The conversation context is emitted on `messages` only when the arriving
/// message — the last non-streaming message of the input — is a user
/// message or a tool result, i.e. exactly when a downstream Chat module has
/// something to respond to. Assistant messages are stored without emitting;
/// streaming partials (`streaming == true`) are ignored entirely, neither
/// stored nor emitted — emit intermediate output from the Chat module's own
/// message port instead. The emitted array is prompt-ready: an optional
/// system message first (when the history holds several, only the last one
/// is kept), then messages starting with a user message and ending with the
/// user message or tool result that triggered the emit.
///
/// With `max_context_tokens` and/or `max_messages` set (> 0), the emitted
/// window is limited: starting from the latest user message, earlier
/// user-headed exchanges are added newest-first until a limit would be
/// exceeded. History that fell out of the window is not sent again, and a
/// session kept in memory drops it. The limits are soft: the
/// minimal window — the system message plus the latest user message
/// (through the tool result, when a tool exchange is in flight) — is always
/// emitted even when it exceeds them, the system message is never trimmed
/// and consumes budget, and tokens are estimated (about 4 characters per
/// token). Set the limits comfortably below the model's context window.
///
/// `max_message_tokens` (> 0) caps each arriving non-system message: an
/// oversized message has the middle of its text replaced with a `[...]`
/// marker before it is stored. When the latest user message plus the system
/// message exceed `max_context_tokens`, the user message is middle-trimmed
/// the same way. Trimmed text replaces the stored message — the original is
/// not kept — and messages already in the session (e.g. resumed history)
/// are not re-trimmed.
///
/// With `summarize_model` set to a provider-prefixed model, history that
/// falls out of the window is not just left out: it is folded into a
/// rolling summary — the previous summary merged with the newly evicted
/// messages by one non-streaming LLM request, without retries — and
/// recorded as a compaction marker. The emitted window then always starts
/// with the injected `[Conversation summary]` block (after the system
/// message), whose tokens count against `max_context_tokens`;
/// `summary_max_tokens` bounds the summary's length. The window is emitted
/// *before* the summarization request, so the downstream turn never waits
/// on it — only this module's own next inputs queue behind the request. On
/// a failed request the evicted history is kept (the session can
/// temporarily exceed the budgets; the emitted window stays bounded) and
/// the next eviction retries, covering it along with anything evicted
/// since. An unparsable `summarize_model` disables summarization with a
/// warning, and history leaves the window unsummarized. In a session file
/// the marker is appended after the messages it summarizes, which stay in
/// the file; a restart resumes from the last marker and does not summarize
/// them again.
///
/// An input on `reset` starts a new session: a fresh `session_id` is issued,
/// written back to the config, and emitted on the `session_id` port, then an
/// empty array is emitted on `messages`. The previous session is left
/// untouched; to resume a past conversation, set `session_id` to its id.
///
/// `session_id` selects the session an input goes to and can change while
/// the module is running: set it by hand, or drive it through the
/// `config:session_id` handle (e.g. with a chat thread id) to keep one
/// conversation per thread. A change applies to the next input — the
/// session is loaded from the store, or created when the id is new — so
/// deliver the id before the message it is for. Every emitted window tags
/// its flow with the session it came from, and inputs arriving on that flow
/// (the assistant reply, tool results) are appended to that session even
/// when `session_id` has moved on meanwhile; interleaved conversations
/// therefore do not mix. Only the active session is held in memory, and a
/// switch reloads it from the store. An id names the session file and must
/// not contain `/`, `\` or `:`.
///
/// A copy made for an instance of the patch (the modules between Enter
/// Instance and Exit Instance) takes a session of its own when it starts,
/// in place of the one it was copied with. In an instance named by a key
/// that is `<session_id>@<key>`, with every byte of the key other than
/// ASCII letters, digits, `.`, `_` and `-` percent-encoded: the same key
/// resumes its session after a restart as long as the patch still has the
/// same `session_id`, so save the patch once the id has been issued, or set
/// one by hand. In an instance made for a single call (Custom Tool's
/// `per_call`) it is a new session each time. Two Messages modules with the
/// same `session_id` share a session in every instance as well. A `reset`
/// inside an instance lasts until the patch stops: the next run takes
/// `<session_id>@<key>` again.
///
/// `session_dir` is applied when the module starts. Changing it while the
/// module is running makes further inputs fail with a config error until
/// the module is restarted.
///
/// Patches saved before session support carried the history in a hidden
/// `messages` config. On the first start that history is imported once into
/// the session store (only if the session has no messages yet); the stale
/// config key is dropped afterwards.
///
/// # Ports
/// - Input `message`: Message or array of messages to append. The context
///   window is emitted only when the last non-streaming message is a user
///   message or tool result. A unit value re-emits the current window
///   without appending — and emits nothing when the context does not end
///   with a user message or tool result
/// - Input `reset`: Start a new session and emit an empty array
/// - Output `messages`: Prompt-ready context window as an array of messages
/// - Output `session_id`: The freshly issued session id, emitted when
///   `reset` switches to a new session
///
/// # Configuration
/// - `session_dir`: Directory for the JSONL session files. Empty: sessions
///   are kept in memory only (default: "")
/// - `max_context_tokens`: Estimated-token budget for the emitted window;
///   history outside the window is not sent again. 0 disables the limit
///   (default: 0)
/// - `max_messages`: Maximum number of emitted messages, counting the
///   system message and an injected compaction summary; history outside the
///   window is not sent again. 0 disables the limit (default: 0)
/// - `max_message_tokens`: Estimated-token cap for each arriving non-system
///   message; the middle of an oversized message is cut before it is
///   stored. 0 disables the cap (default: 0)
/// - `summarize_model`: Provider-prefixed model (e.g. "openai/gpt-5-nano")
///   that folds history leaving the window into a rolling summary. Empty:
///   it leaves the window unsummarized (default: "")
/// - `summary_max_tokens`: Approximate token bound for the rolling summary,
///   passed as prompt guidance and as the request's output-token cap.
///   0: no bound (default: 0)
/// - `session_id`: Session that inputs are appended to; can change while
///   the module is running. Empty: a new session is created and its id is
///   written back to this config. A copy made for an instance replaces it
///   with its own when it starts (default: "")
///
/// # Provider Configuration
/// With `summarize_model` set, the summary request uses the same `models.json`
/// providers (endpoints and API keys) as the `Chat` module.
#[modular_agent(
    title="Messages",
    category=CATEGORY,
    inputs=[PORT_MESSAGE, PORT_RESET],
    outputs=[PORT_MESSAGES, PORT_SESSION_ID],
    string_config(name=CONFIG_SESSION_DIR, default=""),
    integer_config(name=CONFIG_MAX_CONTEXT_TOKENS),
    integer_config(name=CONFIG_MAX_MESSAGES),
    integer_config(name=CONFIG_MAX_MESSAGE_TOKENS),
    string_config(name=CONFIG_SUMMARIZE_MODEL, default=""),
    integer_config(name=CONFIG_SUMMARY_MAX_TOKENS, detail),
    string_config(name=CONFIG_SESSION_ID, default="", detail),
    hint(width = 2, height = 1),
)]
pub struct MessagesModule {
    data: ModuleData,

    /// Active store tagged with the `session_dir` it was created for (empty
    /// for the in-memory store). Keeping it here across stop()/start() is
    /// what preserves in-memory history for the lifetime of the process.
    store: Option<(String, Arc<dyn SessionStore>)>,

    state: SessionState,

    /// Set once a copy made for an instance has replaced the session id it
    /// was copied with. A copy can be stopped and started on its own, and
    /// the id it holds by then is already its own.
    instance_session_taken: bool,

    /// History read from the stale `_messages` config, imported into the
    /// store once on the first `start()`.
    pending_import: Option<Vec<Message>>,
}

impl MessagesModule {
    fn resolve_store(&mut self) -> Result<Arc<dyn SessionStore>> {
        let dir = self.configs()?.get_string_or_default(CONFIG_SESSION_DIR);
        if let Some((store_dir, store)) = &self.store
            && *store_dir == dir
        {
            return Ok(store.clone());
        }
        let store: Arc<dyn SessionStore> = if dir.is_empty() {
            Arc::new(InMemorySessionStore::new())
        } else {
            Arc::new(JsonlSessionStore::new(&dir))
        };
        self.store = Some((dir, store.clone()));
        Ok(store)
    }

    fn store(&self) -> Result<Arc<dyn SessionStore>> {
        let (store_dir, store) = self
            .store
            .as_ref()
            .ok_or_else(|| Error::Other("Session store is not initialized".to_string()))?;
        // The store is bound to session_dir in start(). Failing loudly on a
        // runtime mismatch beats silently writing into the old store while
        // the config points at the new one.
        let dir = self.configs()?.get_string_or_default(CONFIG_SESSION_DIR);
        if *store_dir != dir {
            return Err(Error::InvalidConfig(
                "session_dir changed while the module is running; restart the module to apply it"
                    .to_string(),
            ));
        }
        Ok(store.clone())
    }
}

#[async_trait]
impl AsModule for MessagesModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        // Read the stale key here: ModuleData::new() strips `_`-prefixed
        // config keys preserved by reconcile_spec().
        let pending_import: Option<Vec<Message>> = spec
            .configs
            .as_ref()
            .and_then(|c| c.get(STALE_CONFIG_MESSAGES).ok())
            .and_then(|v| v.to_message_value())
            .map(|v| {
                let arr = if v.is_array() {
                    v.into_array().unwrap_or_default()
                } else {
                    vector![v]
                };
                arr.iter().filter_map(|m| m.as_message().cloned()).collect()
            })
            .filter(|messages: &Vec<Message>| !messages.is_empty());

        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            store: None,
            state: SessionState::default(),
            instance_session_taken: false,
            pending_import,
        })
    }

    async fn start(&mut self) -> Result<()> {
        let store = self.resolve_store()?;

        // Drop the cache so the session is reloaded even when its id is
        // unchanged: the store may be a different one, and a session file
        // holds what the cache has dropped.
        self.state = SessionState::default();
        if !self.instance_session_taken
            && let Some(instance) = self.instance().cloned()
        {
            let base = configured_session_id(self)?;
            publish_session_id(self, &instance_session_id(&base, &instance))?;
            self.instance_session_taken = true;
        }
        let configured_id = configured_session_id(self)?;
        activate_session(self, &store, configured_id).await?;
        let session_id = self.state.session_id()?.to_string();

        // One-way migration of the pre-session `messages` config. The
        // pending history is cleared only once the import is resolved: a
        // mid-import append failure below keeps it, so a retried start()
        // lands in the warn branch and reports the partial state instead of
        // dropping the tail silently.
        if let Some(imported) = self.pending_import.clone() {
            let has_messages = self
                .state
                .entries
                .iter()
                .any(|e| matches!(e, SessionEntry::Message { .. }));
            if has_messages {
                log::warn!(
                    "Skipping legacy `messages` history import ({} messages): \
                     session {session_id} already has messages",
                    imported.len()
                );
            } else {
                for message in imported {
                    if message.streaming {
                        continue;
                    }
                    let entry = SessionEntry::message(message);
                    store.append(&session_id, entry.clone()).await?;
                    self.state.entries.push(entry);
                }
            }
            self.pending_import = None;
        }

        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        process_session_input(self, ctx, port, value).await
    }
}

/// Trim a message history to fit a prompt budget.
///
/// For message streams assembled without the session-backed modules; the
/// Messages module applies its own `max_context_tokens` window before
/// emitting and does not need this module downstream.
///
/// Selects messages from newest to oldest until the budget is exhausted,
/// so the most recent conversation always survives. A leading system
/// message is always kept and counts against the budget. After selection,
/// non-user messages are dropped from the front until the first
/// non-system message is a user message, yielding the (system,) user,
/// (assistant, user)* order providers expect. Unsigned thinking blocks
/// are stripped from the selected messages; signed and redacted blocks
/// are preserved for provider replay. When neither budget is set (both
/// <= 0), the input passes through unchanged; an empty input emits
/// nothing.
///
/// # Ports
/// - Input `messages`: Message or array of messages (full history)
/// - Output `messages`: The trimmed message array
///
/// # Configuration
/// - `max_tokens`: Token budget, using the core `estimate_message_tokens`
///   heuristic (chars/4, flat cost per image). Takes precedence over
///   `max_size` when > 0. In this mode each message is measured after
///   unsigned thinking is stripped — the form actually sent (default: 0)
/// - `max_size`: Legacy byte budget: text bytes, tool-call name and
///   serialized parameter bytes, and estimated image file sizes. Used
///   only when `max_tokens` <= 0 (default: 0)
#[modular_agent(
    title="Messages for Prompt",
    category=CATEGORY,
    inputs=[PORT_MESSAGES],
    outputs=[PORT_MESSAGES],
    integer_config(name=CONFIG_MAX_TOKENS),
    integer_config(name=CONFIG_MAX_SIZE),
    hint(width = 2, height = 1),
)]
pub struct MessagesForPromptModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MessagesForPromptModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let configs = self.configs()?;
        let max_size = configs.get_integer_or_default(CONFIG_MAX_SIZE);
        let max_tokens = configs.get_integer_or_default(CONFIG_MAX_TOKENS);
        if max_size <= 0 && max_tokens <= 0 {
            // Just output the input messages
            self.output(ctx, PORT_MESSAGES, value).await?;
            return Ok(());
        }

        let messages_value = value
            .to_message_value()
            .ok_or_else(|| Error::InvalidValue("Input contains non-Message values".to_string()))?;
        let mut messages = if messages_value.is_array() {
            messages_value.as_array().unwrap().clone()
        } else {
            vector![messages_value]
        };
        if messages.is_empty() {
            return Ok(());
        }

        // The estimated-token budget is more faithful to what providers
        // actually charge, so it takes precedence over the byte budget.
        let use_tokens = max_tokens > 0;
        let budget = if use_tokens {
            max_tokens as u64
        } else {
            max_size as u64
        };
        let mut total: u64 = 0;

        // Extract system message if exists
        let mut system_message: Option<Value> = None;
        if messages.front().unwrap().as_message().unwrap().role == "system" {
            let msg = messages.pop_front().unwrap();
            let m = msg.as_message().unwrap();
            total += if use_tokens {
                estimate_message_tokens(m)
            } else {
                m.text().len() as u64
            };
            system_message = Some(msg);
        }

        // Collect messages in reverse order
        let mut selected_messages: Vec<Value> = Vec::with_capacity(messages.len());
        while !messages.is_empty() {
            let value = messages.pop_back().unwrap();
            let msg = value.as_message().unwrap();

            // Stripping happens before measuring: the stripped form is what
            // actually gets sent, so it is what must fit the budget.
            let stripped = strip_unsigned_thinking(msg);

            let msg_size: u64 = if use_tokens {
                estimate_message_tokens(stripped.as_ref().unwrap_or(msg))
            } else {
                let mut size = msg.text().len() as u64;

                // text() skips image blocks, but their base64 payloads are
                // sent to the provider, so they must count toward the budget
                // — otherwise image tool results measure as ~0 bytes and
                // trimming never triggers.
                if let MessageContent::Blocks(blocks) = &msg.content {
                    for block in blocks {
                        if let ContentBlock::Image { data, .. } = block {
                            size += data.len() as u64;
                        }
                    }
                }

                #[cfg(feature = "image")]
                if let Some(img) = &msg.image {
                    size += img.get_estimated_filesize();
                }

                if let Some(tool_calls) = &msg.tool_calls {
                    for call in tool_calls {
                        size += call.function.name.len() as u64;
                        size += serde_json::to_string(&call.function.parameters)
                            .map_or(0, |s| s.len() as u64);
                    }
                }

                size
            };

            if total + msg_size > budget {
                break;
            }
            total += msg_size;

            if let Some(m) = stripped {
                selected_messages.push(Value::message(m));
            } else {
                selected_messages.push(value);
            }
        }

        // Ensure the first message is user
        while let Some(last_msg) = selected_messages.last() {
            let role = last_msg.as_message().unwrap().role.as_str();
            if role != "user" {
                selected_messages.pop();
            } else {
                break;
            }
        }

        if let Some(system_message) = system_message {
            selected_messages.push(system_message);
        }

        selected_messages.reverse();
        self.output(ctx, PORT_MESSAGES, selected_messages.into())
            .await?;

        Ok(())
    }
}

/// Drop unsigned thinking blocks to save prompt budget when trimming
/// history, flattening back to the legacy string form when only text
/// remains. Signed and redacted blocks survive untouched: Claude requires
/// them verbatim when an extended-thinking + tool-use turn is replayed,
/// so removing them would fail the continuation request. Returns `None`
/// when the message has nothing to strip.
fn strip_unsigned_thinking(msg: &Message) -> Option<Message> {
    fn is_unsigned(block: &ContentBlock) -> bool {
        matches!(
            block,
            ContentBlock::Thinking {
                signature: None,
                redacted: false,
                ..
            }
        )
    }

    let MessageContent::Blocks(blocks) = &msg.content else {
        return None;
    };
    if !blocks.iter().any(is_unsigned) {
        return None;
    }
    let kept: Vec<ContentBlock> = blocks.iter().filter(|b| !is_unsigned(b)).cloned().collect();
    let mut m = msg.clone();
    m.content = if kept.iter().all(|b| matches!(b, ContentBlock::Text { .. })) {
        kept.iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
            .into()
    } else {
        MessageContent::Blocks(kept)
    };
    Some(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use im::hashmap;
    use modular_agent_core::test_utils::{ProbeReceiver, TestProbeModule, probe_receiver};
    use modular_agent_core::{ChannelKey, ConnectionSpec, ModuleStatus};

    /// The prefix `build_context` (modular-agent-core) puts on the injected
    /// summary message.
    const SUMMARY_PREFIX: &str = "[Conversation summary]\n";

    /// `start_patch` returns before the spawned module loop has run
    /// `AsModule::start`; wait until the status flips to `Start` (set under
    /// the same lock as `start()`, so seeing it means `start()` finished).
    async fn wait_until_started(ma: &ModularAgent, module_id: &str) {
        for _ in 0..200 {
            {
                let module = ma.get_module(module_id).unwrap();
                let guard = module.lock().await;
                if *guard.status() == ModuleStatus::Start {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("module {module_id} did not start in time");
    }

    /// Build a running patch with a Messages module (configured via
    /// `configs`) whose `messages` and `session_id` ports each feed a probe.
    async fn setup_messages_module(
        configs: Vec<(&str, Value)>,
    ) -> (ModularAgent, String, String, ProbeReceiver, ProbeReceiver) {
        let ma = ModularAgent::init().unwrap();
        ma.ready().await.unwrap();

        let patch_id = ma.new_patch().unwrap();
        let def = ma.get_module_definition(MessagesModule::DEF_NAME).unwrap();
        let mut spec = def.to_spec();
        {
            let spec_configs = spec.configs.as_mut().unwrap();
            for (key, value) in configs {
                spec_configs.set(key.into(), value);
            }
        }
        let module_id = ma.add_module(patch_id.clone(), spec).await.unwrap();

        let probe_def = ma.get_module_definition(TestProbeModule::DEF_NAME).unwrap();
        let probe_id = ma
            .add_module(patch_id.clone(), probe_def.to_spec())
            .await
            .unwrap();
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: module_id.clone(),
                source_handle: PORT_MESSAGES.into(),
                target: probe_id.clone(),
                target_handle: "value".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let session_probe_id = ma
            .add_module(patch_id.clone(), probe_def.to_spec())
            .await
            .unwrap();
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: module_id.clone(),
                source_handle: PORT_SESSION_ID.into(),
                target: session_probe_id.clone(),
                target_handle: "value".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        let probe_rx = probe_receiver(&ma, &probe_id).await.unwrap();
        let session_rx = probe_receiver(&ma, &session_probe_id).await.unwrap();

        (ma, patch_id, module_id, probe_rx, session_rx)
    }

    async fn try_send(
        ma: &ModularAgent,
        module_id: &str,
        ctx: ModuleContext,
        port: &str,
        value: Value,
    ) -> Result<()> {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        let target = guard.as_module_mut::<MessagesModule>().unwrap();
        AsModule::process(target, ctx, port.to_string(), value).await
    }

    async fn send(ma: &ModularAgent, module_id: &str, port: &str, value: Value) {
        try_send(ma, module_id, ModuleContext::new(), port, value)
            .await
            .unwrap();
    }

    async fn set_session_id(ma: &ModularAgent, module_id: &str, value: Value) {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        guard
            .set_config(CONFIG_SESSION_ID.to_string(), value)
            .unwrap();
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(|m| m.text()).collect()
    }

    async fn session_id_config(ma: &ModularAgent, module_id: &str) -> String {
        let module = ma.get_module(module_id).unwrap();
        let guard = module.lock().await;
        guard
            .configs()
            .unwrap()
            .get_string_or_default(CONFIG_SESSION_ID)
    }

    async fn recv_messages(probe_rx: &ProbeReceiver) -> Vec<Message> {
        let (_ctx, value) = probe_rx.recv().await.unwrap();
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_message().unwrap().clone())
            .collect()
    }

    async fn assert_no_emit(probe_rx: &ProbeReceiver) {
        assert!(
            probe_rx
                .recv_with_timeout(std::time::Duration::from_millis(100))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn messages_module_file_persists_only_finalized_messages() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![(
            CONFIG_SESSION_DIR,
            Value::string(dir.path().to_string_lossy()),
        )])
        .await;

        // A streaming partial is ignored entirely: nothing emitted, nothing
        // stored.
        let mut partial = Message::assistant("Hel".to_string());
        partial.id = Some("m1".to_string());
        partial.streaming = true;
        send(&ma, &module_id, PORT_MESSAGE, partial.into()).await;
        assert_no_emit(&probe_rx).await;

        // A final assistant message is stored but not emitted either.
        let mut fin = Message::assistant("Hello".to_string());
        fin.id = Some("m1".to_string());
        send(&ma, &module_id, PORT_MESSAGE, fin.into()).await;
        assert_no_emit(&probe_rx).await;

        // A fresh replay of the same session contains only the final message.
        let session_id = session_id_config(&ma, &module_id).await;
        let store = JsonlSessionStore::new(dir.path());
        let entries = store.load(&session_id).await.unwrap();
        assert_eq!(entries.len(), 1);
        let SessionEntry::Message { message, .. } = &entries[0] else {
            panic!("expected a Message entry");
        };
        assert!(!message.streaming);
        assert_eq!(message.text(), "Hello");

        // A user arrival emits; the leading assistant cannot head the
        // window, so only the user message appears — but with no limits set
        // nothing is deleted from the store.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("q".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "q");
        assert_eq!(store.load(&session_id).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn messages_module_file_reset_starts_new_session_and_keeps_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx, session_rx) = setup_messages_module(vec![(
            CONFIG_SESSION_DIR,
            Value::string(dir.path().to_string_lossy()),
        )])
        .await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("hello".to_string()).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        let old_session_id = session_id_config(&ma, &module_id).await;

        send(&ma, &module_id, PORT_RESET, Value::unit()).await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 0);

        // A new session id was issued and written back to the config.
        let new_session_id = session_id_config(&ma, &module_id).await;
        assert_ne!(new_session_id, old_session_id);
        assert!(!new_session_id.is_empty());

        // The switch was also published on the session_id output port.
        let (_ctx, value) = session_rx.recv().await.unwrap();
        assert_eq!(value.as_str(), Some(new_session_id.as_str()));

        // The old session file still exists with its entries.
        assert!(dir.path().join(format!("{old_session_id}.jsonl")).exists());
        let store = JsonlSessionStore::new(dir.path());
        let old_entries = store.load(&old_session_id).await.unwrap();
        assert_eq!(old_entries.len(), 1);

        // New inputs land in the new session only.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("next".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "next");
    }

    #[tokio::test]
    async fn messages_module_file_resumes_existing_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let session_id = store.create(SessionMeta::new()).await.unwrap();
        store
            .append(
                &session_id,
                SessionEntry::message(Message::user("a".to_string())),
            )
            .await
            .unwrap();
        store
            .append(
                &session_id,
                SessionEntry::message(Message::assistant("b".to_string())),
            )
            .await
            .unwrap();

        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
            (
                CONFIG_SESSION_DIR,
                Value::string(dir.path().to_string_lossy()),
            ),
            (CONFIG_SESSION_ID, Value::string(session_id.clone())),
        ])
        .await;

        // The replayed history ends with an assistant message, so a unit
        // input emits nothing.
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        // The next user message extends the same session and emits the
        // whole replayed history.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("c".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "a");
        assert_eq!(messages[1].text(), "b");
        assert_eq!(messages[2].text(), "c");
        assert_eq!(store.load(&session_id).await.unwrap().len(), 3);
    }

    const EXT_IN_DEF: &str = "modular_agent_core::channel_module::ExternalChannelInModule";
    const ENTER_DEF: &str = "modular_agent_core::instance_module::EnterInstanceModule";
    const EXIT_DEF: &str = "modular_agent_core::instance_module::ExitInstanceModule";

    /// The channel [`say`] writes to and the path its values carry their
    /// instance key at.
    const THREADS: &str = "threads";
    const THREAD: &str = "thread";

    async fn add_module_with(
        ma: &ModularAgent,
        patch_id: &str,
        def_name: &str,
        configs: Vec<(&str, Value)>,
    ) -> String {
        let mut spec = ma.get_module_definition(def_name).unwrap().to_spec();
        for (key, value) in configs {
            spec.configs.as_mut().unwrap().set(key.into(), value);
        }
        ma.add_module(patch_id.to_string(), spec).await.unwrap()
    }

    /// Build a running patch whose Messages module (configured via
    /// `configs`) is copied for each instance: ExtIn -> Enter Instance ->
    /// Messages -> Exit Instance -> probe. Returns the patch, the Messages
    /// module of the primary instance and the probe's receiver.
    async fn setup_messages_in_instances(
        configs: Vec<(&str, Value)>,
    ) -> (ModularAgent, String, String, ProbeReceiver) {
        let ma = ModularAgent::init().unwrap();
        ma.ready().await.unwrap();

        let patch_id = ma.new_patch().unwrap();
        let ext_in = add_module_with(
            &ma,
            &patch_id,
            EXT_IN_DEF,
            vec![("name", Value::string(THREADS))],
        )
        .await;
        let enter = add_module_with(
            &ma,
            &patch_id,
            ENTER_DEF,
            vec![("key", Value::string(THREAD))],
        )
        .await;
        let module_id = add_module_with(&ma, &patch_id, MessagesModule::DEF_NAME, configs).await;
        let exit = add_module_with(&ma, &patch_id, EXIT_DEF, vec![]).await;
        let probe_id = add_module_with(&ma, &patch_id, TestProbeModule::DEF_NAME, vec![]).await;

        for (source, source_handle, target, target_handle) in [
            (&ext_in, "value", &enter, "value"),
            (&enter, "value", &module_id, PORT_MESSAGE),
            (&module_id, PORT_MESSAGES, &exit, "value"),
            (&exit, "value", &probe_id, "value"),
        ] {
            ma.add_connection(
                &patch_id,
                ConnectionSpec {
                    source: source.clone(),
                    source_handle: source_handle.into(),
                    target: target.clone(),
                    target_handle: target_handle.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }

        ma.start_patch(&patch_id).await.unwrap();
        for id in [&ext_in, &enter, &module_id, &exit, &probe_id] {
            wait_until_started(&ma, id).await;
        }
        let probe_rx = probe_receiver(&ma, &probe_id).await.unwrap();

        (ma, patch_id, module_id, probe_rx)
    }

    /// Send a user message into the instance `thread` names.
    async fn say(ma: &ModularAgent, thread: &str, text: &str) {
        let value = Value::from_json(serde_json::json!({ (THREAD): thread, "content": text }));
        ma.write_channel(
            &ChannelKey::global(THREADS),
            ModuleContext::new(),
            value.unwrap(),
        )
        .await;
    }

    /// The copy of `module_id` each instance of the patch has, oldest
    /// instance first.
    async fn copies_of(ma: &ModularAgent, patch_id: &str, module_id: &str) -> Vec<String> {
        let node_id = ma.get_module_spec(module_id).await.unwrap().node_id;
        ma.get_patch_instances(patch_id)
            .unwrap()
            .iter()
            .map(|instance| instance.modules[&node_id].clone())
            .collect()
    }

    async fn stored_texts(store: &JsonlSessionStore, session_id: &str) -> Vec<String> {
        store
            .load(session_id)
            .await
            .unwrap()
            .iter()
            .filter_map(|entry| match entry {
                SessionEntry::Message { message, .. } => Some(message.text()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn messages_module_file_keeps_a_session_for_each_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_in_instances(vec![(
            CONFIG_SESSION_DIR,
            Value::string(dir.path().to_string_lossy()),
        )])
        .await;
        let base = session_id_config(&ma, &module_id).await;

        say(&ma, "a", "from a").await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["from a"]);
        say(&ma, "b", "from b").await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["from b"]);
        say(&ma, "a", "more from a").await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["from a", "more from a"]
        );

        let store = JsonlSessionStore::new(dir.path());
        assert_eq!(
            stored_texts(&store, &format!("{base}@a")).await,
            ["from a", "more from a"]
        );
        assert_eq!(stored_texts(&store, &format!("{base}@b")).await, ["from b"]);
        assert!(stored_texts(&store, &base).await.is_empty());
    }

    #[tokio::test]
    async fn messages_module_file_resumes_the_session_of_an_instance_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let configs = || {
            vec![
                (
                    CONFIG_SESSION_DIR,
                    Value::string(dir.path().to_string_lossy()),
                ),
                (CONFIG_SESSION_ID, Value::string("support")),
            ]
        };

        let (ma, _patch_id, _module_id, probe_rx) = setup_messages_in_instances(configs()).await;
        say(&ma, "a", "from a").await;
        recv_messages(&probe_rx).await;
        say(&ma, "b", "from b").await;
        recv_messages(&probe_rx).await;
        ma.quit();

        let (ma, _patch_id, _module_id, probe_rx) = setup_messages_in_instances(configs()).await;
        say(&ma, "a", "back in a").await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["from a", "back in a"]
        );
    }

    #[tokio::test]
    async fn messages_module_file_encodes_the_instance_key_in_the_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, _module_id, probe_rx) = setup_messages_in_instances(vec![
            (
                CONFIG_SESSION_DIR,
                Value::string(dir.path().to_string_lossy()),
            ),
            (CONFIG_SESSION_ID, Value::string("support")),
        ])
        .await;

        say(&ma, "C1/17:30 @x", "hello").await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["hello"]);

        let store = JsonlSessionStore::new(dir.path());
        assert_eq!(
            stored_texts(&store, "support@C1%2F17%3A30%20%40x").await,
            ["hello"]
        );
    }

    #[tokio::test]
    async fn messages_module_keeps_the_session_of_its_instance_when_started_again() {
        let (ma, patch_id, module_id, probe_rx) =
            setup_messages_in_instances(vec![(CONFIG_SESSION_ID, Value::string("support"))]).await;
        say(&ma, "a", "from a").await;
        recv_messages(&probe_rx).await;
        let copy = copies_of(&ma, &patch_id, &module_id).await.remove(0);
        assert_eq!(session_id_config(&ma, &copy).await, "support@a");

        ma.stop_module(&copy).await.unwrap();
        ma.start_module(&copy).await.unwrap();
        wait_until_started(&ma, &copy).await;
        assert_eq!(session_id_config(&ma, &copy).await, "support@a");
    }

    #[tokio::test]
    async fn messages_module_file_starts_a_new_session_in_each_scoped_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, patch_id, module_id, _probe_rx) = setup_messages_in_instances(vec![(
            CONFIG_SESSION_DIR,
            Value::string(dir.path().to_string_lossy()),
        )])
        .await;
        let base = session_id_config(&ma, &module_id).await;

        let _first = ma.create_scoped_instance(&patch_id).await.unwrap();
        let _second = ma.create_scoped_instance(&patch_id).await.unwrap();
        let copies = copies_of(&ma, &patch_id, &module_id).await;
        let first = session_id_config(&ma, &copies[0]).await;
        let second = session_id_config(&ma, &copies[1]).await;

        assert_ne!(first, second);
        let store = JsonlSessionStore::new(dir.path());
        for id in [&first, &second] {
            assert!(!id.is_empty());
            assert_ne!(id, &base);
            assert!(!id.contains('@'));
            assert!(store.load(id).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn messages_module_migrates_stale_messages_config_once() {
        let old_messages = Value::array(vector![
            Value::object(hashmap! {
                "role".into() => Value::string("user"),
                "content".into() => Value::string("old user"),
            }),
            Value::object(hashmap! {
                "role".into() => Value::string("assistant"),
                "content".into() => Value::string("old assistant"),
            }),
        ]);
        let (ma, patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(STALE_CONFIG_MESSAGES, old_messages)]).await;

        // The old history landed in the (in-memory) store: a user arrival
        // emits it in full.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("q".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "old user");
        assert_eq!(messages[1].text(), "old assistant");
        assert_eq!(messages[2].text(), "q");

        // A stop()/start() cycle must not import again; the in-memory store
        // is retained across the cycle.
        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;

        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "old user");
        assert_eq!(messages[1].text(), "old assistant");
        assert_eq!(messages[2].text(), "q");
    }

    #[tokio::test]
    async fn messages_module_emits_only_on_user_or_tool_arrivals() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![]).await;

        // Unit input on an empty session emits nothing.
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        // A batch ending with an assistant message appends without emitting;
        // so does a unit input while the context ends with an assistant.
        let batch = Value::array(vector![
            Message::user("a".to_string()).into(),
            Message::assistant("b".to_string()).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;
        assert_no_emit(&probe_rx).await;
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        // A user arrival emits the accumulated context in order.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("c".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "a");
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[1].text(), "b");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[2].text(), "c");

        // Unit input now re-emits the same window.
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 3);
    }

    #[tokio::test]
    async fn messages_module_tool_result_emits_whole_exchange() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![]).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("q".to_string()).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);

        // The assistant's tool call appends silently; the tool result
        // re-emits the context so a downstream Chat module can continue.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("calling".to_string()).into(),
        )
        .await;
        assert_no_emit(&probe_rx).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::tool("my_tool".to_string(), "result".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "q");
        assert_eq!(messages[1].text(), "calling");
        assert_eq!(messages[2].role, "tool");
    }

    #[tokio::test]
    async fn messages_module_tool_tail_without_user_emits_nothing() {
        // A tool exchange with no user message anywhere (e.g. right after a
        // reset raced a tool loop) has no window head: nothing is emitted
        // and nothing is deleted, even with limits active.
        let (ma, _patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_CONTEXT_TOKENS, Value::integer(5))]).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("calling".to_string()).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::tool("my_tool".to_string(), "result".to_string()).into(),
        )
        .await;
        assert_no_emit(&probe_rx).await;

        // The exchange is still in the session: the next user arrival
        // emits, with the orphan exchange excluded from the window.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("q".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "q");
    }

    #[tokio::test]
    async fn messages_module_window_prunes_history_from_memory_store() {
        let (ma, patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15))]).await;

        // 10 tokens each: the pair plus the 2-token anchor breaks the budget.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("x".repeat(40)).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("y".repeat(40)).into(),
        )
        .await;
        assert_no_emit(&probe_rx).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("zzzzzzzz".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "zzzzzzzz");

        // The old pair was deleted from the store too: a restart replays
        // only the surviving window.
        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "zzzzzzzz");
    }

    #[tokio::test]
    async fn messages_module_max_messages_counts_system_message() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_MESSAGES, Value::integer(3))]).await;

        let batch = Value::array(vector![
            Message::system("sys".to_string()).into(),
            Message::user("u1".to_string()).into(),
            Message::assistant("a1".to_string()).into(),
            Message::user("u2".to_string()).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;

        // system + u2 = 2; adding the (u1, a1) pair would make 4 > 3.
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].text(), "u2");

        // The pair was pruned; the system message survives.
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
    }

    #[tokio::test]
    async fn messages_module_trims_oversized_latest_user_and_stores_it() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_CONTEXT_TOKENS, Value::integer(12))]).await;

        // The system message (10 tokens) leaves 2 tokens for the user: the
        // user text is middle-trimmed down to the floor, the system message
        // is left whole.
        let batch = Value::array(vector![
            Message::system("s".repeat(40)).into(),
            Message::user(format!("{}{}", "h".repeat(200), "t".repeat(200))).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text().len(), 40);
        let user_text = messages[1].text();
        assert!(user_text.contains(TRIM_MARKER));
        assert!(user_text.starts_with('h'));
        assert!(user_text.ends_with('t'));
        assert!(user_text.len() < 100);

        // The trimmed form is what was stored.
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages[1].text(), user_text);
    }

    #[tokio::test]
    async fn messages_module_caps_each_arriving_message_except_system() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_MESSAGE_TOKENS, Value::integer(10))]).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("q".to_string()).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("a".repeat(400)).into(),
        )
        .await;
        assert_no_emit(&probe_rx).await;

        // The oversized assistant message was stored middle-trimmed; a
        // system message is never capped.
        let batch = Value::array(vector![
            Message::system("s".repeat(400)).into(),
            Message::user("u2".to_string()).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[0].text().len(), 400);
        assert_eq!(messages[1].text(), "q");
        let assistant_text = messages[2].text();
        assert!(assistant_text.contains(TRIM_MARKER));
        assert!(assistant_text.len() < 100);
        assert_eq!(messages[3].text(), "u2");
    }

    #[tokio::test]
    async fn messages_module_keeps_only_last_system_and_prunes_older_ones() {
        let (ma, patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_CONTEXT_TOKENS, Value::integer(1000))]).await;

        let batch = Value::array(vector![
            Message::system("one".to_string()).into(),
            Message::user("u1".to_string()).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 2);

        let batch = Value::array(vector![
            Message::system("two".to_string()).into(),
            Message::user("u2".to_string()).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "two");
        assert_eq!(messages[1].text(), "u1");
        assert_eq!(messages[2].text(), "u2");

        // The superseded system message was pruned from the store.
        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "two");
    }

    /// Appends a compaction marker whose `first_kept_id` is the entry of
    /// the stored message with `first_kept_text`, mimicking what an earlier
    /// summarization run leaves behind.
    async fn append_marker(
        ma: &ModularAgent,
        module_id: &str,
        summary: &str,
        first_kept_text: &str,
    ) {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        let target = guard.as_module_mut::<MessagesModule>().unwrap();
        let first_kept_id = target
            .state
            .entries
            .iter()
            .find_map(|e| match e {
                SessionEntry::Message { id, message, .. } if message.text() == first_kept_text => {
                    Some(id.clone())
                }
                _ => None,
            })
            .unwrap();
        let entry = SessionEntry::compaction(summary.to_string(), first_kept_id, None);
        let session_id = target.state.session_id().unwrap().to_string();
        target
            .store()
            .unwrap()
            .append(&session_id, entry.clone())
            .await
            .unwrap();
        target.state.entries.push(entry);
    }

    #[tokio::test]
    async fn messages_module_prunes_hidden_history_but_keeps_live_marker() {
        let (ma, patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_CONTEXT_TOKENS, Value::integer(1000))]).await;

        let batch = Value::array(vector![
            Message::user("a".to_string()).into(),
            Message::assistant("b".to_string()).into(),
            Message::user("c".to_string()).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 3);
        append_marker(&ma, &module_id, "S", "b").await;

        // The summary stays in the window, so the marker survives while
        // the history it hides ("a") is pruned.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("d".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].text(), "[Conversation summary]\nS");

        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].text(), "[Conversation summary]\nS");
        assert_eq!(messages[1].text(), "b");
        assert_eq!(messages[2].text(), "c");
        assert_eq!(messages[3].text(), "d");
    }

    #[tokio::test]
    async fn messages_module_drops_marker_when_summary_leaves_window() {
        let (ma, patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15))]).await;

        let batch = Value::array(vector![
            Message::user("a".to_string()).into(),
            Message::assistant("b".to_string()).into(),
            Message::user("c".to_string()).into(),
        ]);
        send(&ma, &module_id, PORT_MESSAGE, batch).await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 3);
        append_marker(&ma, &module_id, "S", "b").await;

        // The 10-token user pushes the summary (and "b") out of the window;
        // the marker is deleted along with the history it covered.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("d".repeat(40)).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), "c");
        assert_eq!(messages[1].text(), "d".repeat(40));

        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), "c");
    }

    #[tokio::test]
    async fn messages_module_switches_sessions_on_session_id_change() {
        let dir = tempfile::tempdir().unwrap();
        for session_dir in [String::new(), dir.path().to_string_lossy().to_string()] {
            let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
                (CONFIG_SESSION_DIR, Value::string(session_dir.clone())),
                (CONFIG_SESSION_ID, Value::string("thread-a")),
            ])
            .await;

            send(
                &ma,
                &module_id,
                PORT_MESSAGE,
                Message::user("a1".to_string()).into(),
            )
            .await;
            assert_eq!(texts(&recv_messages(&probe_rx).await), ["a1"]);
            send(
                &ma,
                &module_id,
                PORT_MESSAGE,
                Message::assistant("ra1".to_string()).into(),
            )
            .await;

            // A session the store has never seen starts empty.
            set_session_id(&ma, &module_id, Value::string("thread-b")).await;
            send(
                &ma,
                &module_id,
                PORT_MESSAGE,
                Message::user("b1".to_string()).into(),
            )
            .await;
            assert_eq!(texts(&recv_messages(&probe_rx).await), ["b1"]);

            // Switching back reloads the first session's history.
            set_session_id(&ma, &module_id, Value::string("thread-a")).await;
            send(
                &ma,
                &module_id,
                PORT_MESSAGE,
                Message::user("a2".to_string()).into(),
            )
            .await;
            assert_eq!(
                texts(&recv_messages(&probe_rx).await),
                ["a1", "ra1", "a2"],
                "session_dir = {session_dir:?}"
            );
        }
    }

    #[tokio::test]
    async fn messages_module_routes_flow_inputs_to_the_session_of_their_window() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) =
            setup_messages_module(vec![(CONFIG_SESSION_ID, Value::string("thread-a"))]).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("a1".to_string()).into(),
        )
        .await;
        let (flow_a, _window) = probe_rx.recv().await.unwrap();

        // Another thread takes over while the first one's reply is pending.
        set_session_id(&ma, &module_id, Value::string("thread-b")).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("b1".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["b1"]);

        // The late reply arrives on the first thread's flow and lands in
        // that thread's session, not in the configured one.
        try_send(
            &ma,
            &module_id,
            flow_a,
            PORT_MESSAGE,
            Message::assistant("ra1".to_string()).into(),
        )
        .await
        .unwrap();
        assert_no_emit(&probe_rx).await;
        assert_eq!(session_id_config(&ma, &module_id).await, "thread-b");

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("b2".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["b1", "b2"]);

        set_session_id(&ma, &module_id, Value::string("thread-a")).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("a2".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["a1", "ra1", "a2"]);
    }

    #[tokio::test]
    async fn messages_module_prunes_only_the_active_session() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
            (CONFIG_MAX_MESSAGES, Value::integer(2)),
            (CONFIG_SESSION_ID, Value::string("thread-a")),
        ])
        .await;

        for (session_id, user) in [("thread-a", "a1"), ("thread-b", "b1")] {
            set_session_id(&ma, &module_id, Value::string(session_id)).await;
            send(
                &ma,
                &module_id,
                PORT_MESSAGE,
                Message::user(user.to_string()).into(),
            )
            .await;
            assert_eq!(texts(&recv_messages(&probe_rx).await), [user]);
            send(
                &ma,
                &module_id,
                PORT_MESSAGE,
                Message::assistant("reply".to_string()).into(),
            )
            .await;
        }

        // The second exchange pushes the first one out of thread-b's window.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("b2".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["b2"]);

        let module = ma.get_module(&module_id).unwrap();
        let mut guard = module.lock().await;
        let store = guard
            .as_module_mut::<MessagesModule>()
            .unwrap()
            .store()
            .unwrap();
        assert_eq!(store.load("thread-b").await.unwrap().len(), 1);
        assert_eq!(store.load("thread-a").await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn messages_module_rejects_unusable_session_id() {
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![]).await;

        for session_id in [Value::string("../escape"), Value::integer(42)] {
            set_session_id(&ma, &module_id, session_id).await;
            let result = try_send(
                &ma,
                &module_id,
                ModuleContext::new(),
                PORT_MESSAGE,
                Message::user("hello".to_string()).into(),
            )
            .await;
            assert!(matches!(result, Err(Error::InvalidConfig(_))));
            assert_no_emit(&probe_rx).await;
        }
    }

    #[tokio::test]
    async fn messages_module_file_keeps_history_that_left_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
            (
                CONFIG_SESSION_DIR,
                Value::string(dir.path().to_string_lossy()),
            ),
            (CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15)),
        ])
        .await;

        // 10 tokens each: the pair does not fit next to a later user message.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("x".repeat(40)).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("y".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("u2".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["u2"]);

        let session_id = session_id_config(&ma, &module_id).await;
        let store = JsonlSessionStore::new(dir.path());
        assert_eq!(store.load(&session_id).await.unwrap().len(), 3);

        // A restart reads the whole file back; the window is still the
        // budgeted one, and the file goes on growing.
        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("a2".to_string()).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("u3".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["u2", "a2", "u3"]);
        assert_eq!(store.load(&session_id).await.unwrap().len(), 5);
    }

    /// Serves canned OpenAI /chat/completions responses over a raw TCP
    /// socket, one connection per response (`connection: close` defeats
    /// reqwest's keep-alive pooling). Request bodies are forwarded on the
    /// returned channel; `Err` entries answer with HTTP 500.
    #[cfg(feature = "openai")]
    async fn spawn_mock_openai(
        responses: Vec<Result<&'static str, ()>>,
    ) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let body = loop {
                    let n = socket.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                        let content_length: usize = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        let body_start = header_end + 4;
                        if buf.len() >= body_start + content_length {
                            break Some(
                                String::from_utf8_lossy(
                                    &buf[body_start..body_start + content_length],
                                )
                                .to_string(),
                            );
                        }
                    }
                };
                let Some(body) = body else {
                    return;
                };
                let _ = tx.send(body);
                let payload = match response {
                    Ok(content) => {
                        let json = serde_json::json!({
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": content},
                                "finish_reason": "stop",
                            }],
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{}",
                            json.len(),
                            json
                        )
                    }
                    Err(()) => "HTTP/1.1 500 Internal Server Error\r\n\
                                content-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = socket.write_all(payload.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (url, rx)
    }

    /// Registers a provider for the mock server and returns a model string
    /// routed to it. The ID carries the port, so concurrent tests do not
    /// share a provider.
    #[cfg(feature = "openai")]
    fn mock_openai_model(url: &str) -> String {
        let port = url.rsplit(':').next().unwrap();
        let id = format!("mock-openai-{port}");
        crate::models_config::test_support::register_test_provider(
            &id,
            &format!(r#"{{ "baseUrl": "{url}", "api": "openai-completions" }}"#),
        );
        format!("{id}/test")
    }

    /// The summarization prompt sent in a mock request body.
    #[cfg(feature = "openai")]
    fn request_prompt(body: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["messages"][0]["content"].as_str().unwrap().to_string()
    }

    /// (message entries, compaction entries, latest summary) of the module's
    /// session cache.
    async fn entry_stats(ma: &ModularAgent, module_id: &str) -> (usize, usize, Option<String>) {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        let target = guard.as_module_mut::<MessagesModule>().unwrap();
        let mut messages = 0;
        let mut markers = 0;
        let mut summary = None;
        for entry in &target.state.entries {
            match entry {
                SessionEntry::Message { .. } => messages += 1,
                SessionEntry::Compaction { summary: s, .. } => {
                    markers += 1;
                    summary = Some(s.clone());
                }
            }
        }
        (messages, markers, summary)
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn messages_module_summarizes_evicted_history_incrementally() {
        let (url, mut request_rx) = spawn_mock_openai(vec![Ok("SUM"), Ok("SUM2")]).await;
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
            (CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15)),
            (
                CONFIG_SUMMARIZE_MODEL,
                Value::string(mock_openai_model(&url)),
            ),
            (CONFIG_SUMMARY_MAX_TOKENS, Value::integer(5)),
        ])
        .await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("x".repeat(40)).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("y".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("zzzzzzzz".to_string()).into(),
        )
        .await;

        // The eviction turn emits its window before the summary exists.
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "zzzzzzzz");

        // First request: fresh-summary prompt with the size hint and cap.
        let body = request_rx.recv().await.unwrap();
        let prompt = request_prompt(&body);
        assert!(prompt.contains("Summarize the following conversation"));
        assert!(!prompt.contains("Current summary:"));
        assert!(prompt.contains("Keep the summary under approximately 5 tokens."));
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["max_tokens"], 5);

        // The evicted pair was folded into one marker.
        assert_eq!(
            entry_stats(&ma, &module_id).await,
            (1, 1, Some("SUM".to_string()))
        );
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), format!("{SUMMARY_PREFIX}SUM"));
        assert_eq!(messages[1].text(), "zzzzzzzz");

        // Second eviction: the emitted head still carries the old summary
        // (the window goes out before the summarization request), and the
        // request merges into it.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("b".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("uu".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), format!("{SUMMARY_PREFIX}SUM"));
        assert_eq!(messages[1].text(), "uu");
        let prompt = request_prompt(&request_rx.recv().await.unwrap());
        assert!(prompt.contains("Current summary:\nSUM"));

        assert_eq!(
            entry_stats(&ma, &module_id).await,
            (1, 1, Some("SUM2".to_string()))
        );
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages[0].text(), format!("{SUMMARY_PREFIX}SUM2"));
        assert_eq!(messages[1].text(), "uu");
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn messages_module_keeps_history_when_summarize_fails() {
        let (url, _request_rx) = spawn_mock_openai(vec![Err(()), Ok("SUM")]).await;
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
            (CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15)),
            (
                CONFIG_SUMMARIZE_MODEL,
                Value::string(mock_openai_model(&url)),
            ),
        ])
        .await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("x".repeat(40)).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("y".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("zzzzzzzz".to_string()).into(),
        )
        .await;

        // The window still goes out, but the failed request keeps the
        // evicted pair on file for the next attempt.
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        assert_eq!(entry_stats(&ma, &module_id).await, (3, 0, None));

        // The next eviction retries, covering the previously kept pair.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("b".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("uu".to_string()).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 3);
        assert_eq!(
            entry_stats(&ma, &module_id).await,
            (3, 1, Some("SUM".to_string()))
        );
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages[0].text(), format!("{SUMMARY_PREFIX}SUM"));
    }

    #[tokio::test]
    async fn messages_module_deletes_history_on_invalid_summarize_model() {
        // No provider prefix: the parse fails before any request, and
        // eviction falls back to plain deletion.
        let (ma, _patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
            (CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15)),
            (CONFIG_SUMMARIZE_MODEL, Value::string("bogus")),
        ])
        .await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("x".repeat(40)).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("y".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("zzzzzzzz".to_string()).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        assert_eq!(entry_stats(&ma, &module_id).await, (1, 0, None));
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn messages_module_file_resumes_from_the_last_marker_without_summarizing_again() {
        let (url, mut request_rx) = spawn_mock_openai(vec![Ok("SUM"), Ok("SUM2")]).await;
        let dir = tempfile::tempdir().unwrap();
        let (ma, patch_id, module_id, probe_rx, _session_rx) = setup_messages_module(vec![
            (
                CONFIG_SESSION_DIR,
                Value::string(dir.path().to_string_lossy()),
            ),
            (CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15)),
            (
                CONFIG_SUMMARIZE_MODEL,
                Value::string(mock_openai_model(&url)),
            ),
        ])
        .await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("x".repeat(40)).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("y".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("u2".to_string()).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);
        let prompt = request_prompt(&request_rx.recv().await.unwrap());
        assert!(prompt.contains(&"x".repeat(40)));

        // The marker follows the messages it summarizes, which stay in the
        // file.
        let session_id = session_id_config(&ma, &module_id).await;
        let store = JsonlSessionStore::new(dir.path());
        let entries = store.load(&session_id).await.unwrap();
        assert_eq!(entries.len(), 4);
        assert!(matches!(
            entries.last().unwrap(),
            SessionEntry::Compaction { summary, .. } if summary == "SUM"
        ));

        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), format!("{SUMMARY_PREFIX}SUM"));
        assert_eq!(messages[1].text(), "u2");

        // The next eviction, with the whole file loaded, merges only what
        // left the window since the marker into its summary.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("b".repeat(40)).into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("u3".to_string()).into(),
        )
        .await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), format!("{SUMMARY_PREFIX}SUM"));
        assert_eq!(messages[1].text(), "u3");
        let prompt = request_prompt(&request_rx.recv().await.unwrap());
        assert!(prompt.contains("Current summary:\nSUM"));
        assert!(prompt.contains(&"b".repeat(40)));
        assert!(!prompt.contains(&"x".repeat(40)));
        assert!(!prompt.contains(&"y".repeat(40)));

        assert_eq!(
            entry_stats(&ma, &module_id).await,
            (1, 1, Some("SUM2".to_string()))
        );
        let entries = store.load(&session_id).await.unwrap();
        assert_eq!(entries.len(), 7);
        assert!(matches!(
            entries.last().unwrap(),
            SessionEntry::Compaction { summary, .. } if summary == "SUM2"
        ));
    }

    #[test]
    fn test_select_window_pins_summary_head() {
        // 40-char messages estimate to 10 tokens; the summary head weighs
        // 10 and the anchor 2.
        let summary = Message::user(format!("{SUMMARY_PREFIX}{}", "s".repeat(17)));
        let context = [
            summary.clone(),
            plain("user", &"u".repeat(40)),
            plain("assistant", &"a".repeat(40)),
            plain("user", "zzzzzzzz"),
        ];

        // Unpinned, the (u, a) pair fits in 25 tokens and the summary group
        // is the one that falls out.
        let window = select_window(&context, 25, 0, false).unwrap();
        assert_eq!(window.cut, 1);
        assert!(!window.pinned_summary);

        // Pinned, the summary's 10 tokens count first and push the pair out.
        let window = select_window(&context, 25, 0, true).unwrap();
        assert_eq!(window.cut, 3);
        assert!(window.pinned_summary);

        // With the summary as the only user message (anchor == 0), the cut
        // is normalized past the pinned head instead of double-emitting it.
        let context = [summary, plain("assistant", "a"), plain("tool", "t")];
        assert_eq!(select_window(&context, 0, 0, false).unwrap().cut, 0);
        let window = select_window(&context, 0, 0, true).unwrap();
        assert_eq!(window.cut, 1);
        assert!(window.pinned_summary);
    }

    #[test]
    fn test_prunable_keeps_latest_marker_when_summary_pinned() {
        let m1 = SessionEntry::message(plain("user", "u1"));
        let m2 = SessionEntry::message(plain("assistant", "a1"));
        let m3 = SessionEntry::message(plain("user", "u2"));
        let marker_old = SessionEntry::compaction("S0".to_string(), m1.id().to_string(), None);
        let marker_new = SessionEntry::compaction("S1".to_string(), m2.id().to_string(), None);
        let entries = [
            m1.clone(),
            marker_old.clone(),
            m2.clone(),
            m3.clone(),
            marker_new,
        ];

        // build_context: injected summary (no entry id), then m2, m3.
        let (context_ids, _context): (Vec<Option<String>>, Vec<Message>) =
            build_context_with_ids(&entries).into_iter().unzip();
        assert_eq!(context_ids[0], None);

        // A pinned-summary window that evicts m2: the latest marker and the
        // first kept message survive, everything the summary covers goes.
        let window = Window {
            cut: 2,
            pinned_system: None,
            pinned_summary: true,
        };
        let prunable = prunable_entry_ids(&entries, &context_ids, &window);
        assert_eq!(prunable.first_kept_entry_id.as_deref(), Some(m3.id()));
        let mut expected = vec![
            m1.id().to_string(),
            marker_old.id().to_string(),
            m2.id().to_string(),
        ];
        expected.sort();
        let mut ids = prunable.ids;
        ids.sort();
        assert_eq!(ids, expected);
    }

    fn plain(role: &str, text: &str) -> Message {
        match role {
            "user" => Message::user(text.to_string()),
            "assistant" => Message::assistant(text.to_string()),
            "system" => Message::system(text.to_string()),
            "tool" => Message::tool("t".to_string(), text.to_string()),
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_select_window_requires_user_or_tool_tail() {
        assert!(select_window(&[], 0, 0, false).is_none());
        assert!(
            select_window(&[plain("user", "u"), plain("assistant", "a")], 0, 0, false).is_none()
        );
        // A tool tail with no user anywhere has no window head.
        assert!(
            select_window(&[plain("assistant", "a"), plain("tool", "t")], 0, 0, false).is_none()
        );
    }

    #[test]
    fn test_select_window_adds_pairs_until_budget() {
        let context = vec![
            plain("user", &"1".repeat(40)),
            plain("assistant", &"2".repeat(40)),
            plain("user", &"3".repeat(40)),
            plain("assistant", &"4".repeat(40)),
            plain("user", "55555555"),
        ];
        // anchor 2 + newest pair 20 = 22 fits 25; the next pair would not.
        let window = select_window(&context, 25, 0, false).unwrap();
        assert_eq!(window.cut, 2);
        assert_eq!(window.pinned_system, None);

        // No limits: everything is kept.
        assert_eq!(select_window(&context, 0, 0, false).unwrap().cut, 0);
    }

    #[test]
    fn test_select_window_minimal_window_ignores_budgets() {
        let context = vec![
            plain("system", &"s".repeat(40)),
            plain("user", &"u".repeat(40)),
        ];
        let window = select_window(&context, 5, 1, false).unwrap();
        assert_eq!(window.cut, 1);
        assert_eq!(window.pinned_system, Some(0));
    }

    #[test]
    fn test_select_window_counts_messages_including_system() {
        let context = vec![
            plain("system", "s"),
            plain("user", "u1"),
            plain("assistant", "a1"),
            plain("user", "u2"),
        ];
        assert_eq!(select_window(&context, 0, 4, false).unwrap().cut, 1);
        assert_eq!(select_window(&context, 0, 3, false).unwrap().cut, 3);
    }

    #[test]
    fn test_select_window_keeps_tool_exchange_atomic() {
        let context = vec![
            plain("user", &"1".repeat(40)),
            plain("assistant", &"2".repeat(40)),
            plain("user", &"3".repeat(40)),
            plain("assistant", &"4".repeat(40)),
            plain("tool", &"5".repeat(40)),
            plain("user", "66666666"),
        ];
        // The (user, assistant, tool) group is added as one unit: 2 + 30
        // fits 35, the next pair would not.
        let window = select_window(&context, 35, 0, false).unwrap();
        assert_eq!(window.cut, 2);

        // A tool tail's minimal window runs from the latest user.
        let window = select_window(&context[..5], 1, 0, false).unwrap();
        assert_eq!(window.cut, 2);
    }

    #[test]
    fn test_select_window_pins_last_system_and_excludes_orphans() {
        let context = vec![
            plain("system", "s1"),
            plain("user", "u1"),
            plain("system", "s2"),
            plain("user", "u2"),
        ];
        let window = select_window(&context, 0, 0, false).unwrap();
        assert_eq!(window.cut, 1);
        assert_eq!(window.pinned_system, Some(2));

        // A leading assistant can never head the window.
        let context = vec![
            plain("assistant", "orphan"),
            plain("user", "u1"),
            plain("assistant", "a1"),
            plain("user", "u2"),
        ];
        assert_eq!(select_window(&context, 0, 0, false).unwrap().cut, 1);

        // Consecutive users each form their own group.
        let context = vec![
            plain("user", "u1"),
            plain("user", "u2"),
            plain("user", "u3"),
        ];
        assert_eq!(select_window(&context, 0, 0, false).unwrap().cut, 0);
    }

    #[test]
    fn test_middle_trim_replaces_middle_with_marker() {
        let message = Message::user(format!("{}{}", "h".repeat(200), "t".repeat(200)));
        let trimmed = middle_trim(&message, 20).expect("should trim");
        let text = trimmed.text();
        assert!(text.contains(TRIM_MARKER));
        assert!(text.starts_with('h'));
        assert!(text.ends_with('t'));
        assert!(text.len() <= 80);
        assert!(estimate_message_tokens(&trimmed) <= 20);

        // A message within budget is left alone.
        assert!(middle_trim(&Message::user("short".to_string()), 20).is_none());
    }

    #[test]
    fn test_middle_trim_floor_keeps_a_stub() {
        let message = Message::user("a".repeat(100));
        let trimmed = middle_trim(&message, 0).expect("should trim");
        let text = trimmed.text();
        assert_eq!(text.len(), 2 * TRIM_FLOOR_BYTES + TRIM_MARKER.len());
        assert!(text.contains(TRIM_MARKER));
    }

    #[test]
    fn test_middle_trim_cuts_on_char_boundaries() {
        let message = Message::user("あ".repeat(200));
        let trimmed = middle_trim(&message, 20).expect("should trim");
        let text = trimmed.text();
        assert!(text.contains(TRIM_MARKER));
        assert!(text.starts_with('あ'));
        assert!(text.ends_with('あ'));
    }

    #[test]
    fn test_middle_trim_blocks_keeps_non_text_blocks() {
        let mut message = Message::user(String::new());
        message.content = MessageContent::Blocks(vec![
            ContentBlock::Image {
                data: "A".repeat(100),
                mime_type: "image/png".to_string(),
            },
            ContentBlock::Text {
                text: "b".repeat(400),
            },
        ]);
        let trimmed = middle_trim(&message, 10).expect("should trim");
        let MessageContent::Blocks(blocks) = &trimmed.content else {
            panic!("expected blocks");
        };
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], ContentBlock::Image { data, .. } if data.len() == 100));
        let ContentBlock::Text { text } = &blocks[1] else {
            panic!("expected a text block");
        };
        assert!(text.contains(TRIM_MARKER));
        assert!(text.len() < 100);
    }

    #[test]
    fn test_add_message() {
        // () + user
        // result should be the user message
        let value = Value::unit();
        let msg = Message::user("Hello".to_string());
        let result = append_message(value, msg);
        assert!(result.is_message());
        let result_msg = result.as_message().unwrap();
        assert_eq!(result_msg.role, "user");
        assert_eq!(result_msg.text(), "Hello");

        // string + assistant
        // result should be an array with user and assistant messages
        let value = Value::string("How are you?");
        let msg = Message::assistant("Hello".to_string());
        let result = append_message(value, msg);
        assert!(result.is_array());
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        let msg0 = &arr[0].as_message().unwrap();
        assert_eq!(msg0.role, "user");
        assert_eq!(msg0.text(), "How are you?");
        let msg1 = &arr[1].as_message().unwrap();
        assert_eq!(msg1.role, "assistant");
        assert_eq!(msg1.text(), "Hello");

        // object + user
        // result should be an array with the original object and the new user message
        let value = Value::object(hashmap! {
            "role".into() => Value::string("system"),
            "content".into() => Value::string("I am fine."),
        });
        let msg = Message::user("Hello".to_string());
        let result = append_message(value, msg);
        assert!(result.is_array());
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        let msg0 = &arr[0].as_message().unwrap();
        assert_eq!(msg0.role, "system");
        assert_eq!(msg0.text(), "I am fine.");
        let msg1 = &arr[1].as_message().unwrap();
        assert_eq!(msg1.role, "user");
        assert_eq!(msg1.text(), "Hello");

        // array + user
        // result should be the original array with the new user message appended
        let value = Value::array(vector![
            Value::object(hashmap! {
                "role".into() => Value::string("system"),
                "content".into() => Value::string("Welcome!"),
            }),
            Value::object(hashmap! {
                "role".into() => Value::string("assistant"),
                "content".into() => Value::string("Hello!"),
            }),
        ]);
        let msg = Message::user("How are you?".to_string());
        let result = append_message(value, msg);
        assert!(result.is_array());
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        let msg0 = &arr[0].as_message().unwrap();
        assert_eq!(msg0.role, "system");
        assert_eq!(msg0.text(), "Welcome!");
        let msg1 = &arr[1].as_message().unwrap();
        assert_eq!(msg1.role, "assistant");
        assert_eq!(msg1.text(), "Hello!");
        let msg2 = &arr[2].as_message().unwrap();
        assert_eq!(msg2.role, "user");
        assert_eq!(msg2.text(), "How are you?");

        // image + user
        #[cfg(feature = "image")]
        {
            let img = Value::image(modular_agent_core::PhotonImage::new(vec![0u8; 4], 1, 1));
            let msg = Message::user("Check this image".to_string());
            let result = append_message(img, msg);
            assert!(result.is_array());
            let arr = result.as_array().unwrap();
            assert_eq!(arr.len(), 1);
            let msg0 = &arr[0].as_message().unwrap();
            assert_eq!(msg0.role, "user");
            assert_eq!(msg0.text(), "Check this image");
            assert!(msg0.image.is_some());
        }
    }

    #[test]
    fn test_strip_unsigned_thinking_flattens_to_text() {
        let mut msg = Message::assistant(String::new());
        msg.content = MessageContent::Blocks(vec![
            ContentBlock::Thinking {
                thinking: "unsigned trace".to_string(),
                signature: None,
                redacted: false,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
            },
        ]);
        let stripped = strip_unsigned_thinking(&msg).expect("should strip");
        assert_eq!(stripped.content, MessageContent::Text("answer".to_string()));
    }

    #[test]
    fn test_strip_unsigned_thinking_keeps_signed_and_redacted_blocks() {
        // Signed / redacted thinking must survive trimming: Claude replays
        // them on extended-thinking + tool-use continuations.
        let signed = ContentBlock::Thinking {
            thinking: "signed trace".to_string(),
            signature: Some("sig123".to_string()),
            redacted: false,
        };
        let redacted = ContentBlock::Thinking {
            thinking: "ciphertext".to_string(),
            signature: None,
            redacted: true,
        };
        let text = ContentBlock::Text {
            text: "answer".to_string(),
        };

        let mut msg = Message::assistant(String::new());
        msg.content = MessageContent::Blocks(vec![
            signed.clone(),
            ContentBlock::Thinking {
                thinking: "unsigned trace".to_string(),
                signature: None,
                redacted: false,
            },
            redacted.clone(),
            text.clone(),
        ]);
        let stripped = strip_unsigned_thinking(&msg).expect("should strip");
        assert_eq!(
            stripped.content,
            MessageContent::Blocks(vec![signed, redacted, text])
        );
    }

    #[test]
    fn test_strip_unsigned_thinking_none_when_nothing_to_strip() {
        // Plain text and fully signed content pass through untouched so the
        // caller keeps the original Value.
        let msg = Message::assistant("plain".to_string());
        assert!(strip_unsigned_thinking(&msg).is_none());

        let mut msg = Message::assistant(String::new());
        msg.content = MessageContent::Blocks(vec![
            ContentBlock::Thinking {
                thinking: "signed".to_string(),
                signature: Some("sig".to_string()),
                redacted: false,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
            },
        ]);
        assert!(strip_unsigned_thinking(&msg).is_none());
    }

    /// Build a running patch with a MessagesForPromptModule (configured via
    /// `configs`) whose `messages` port feeds a probe.
    async fn setup_prompt_module(
        configs: Vec<(&str, Value)>,
    ) -> (ModularAgent, String, ProbeReceiver) {
        let ma = ModularAgent::init().unwrap();
        ma.ready().await.unwrap();

        let patch_id = ma.new_patch().unwrap();
        let def = ma
            .get_module_definition(MessagesForPromptModule::DEF_NAME)
            .unwrap();
        let mut spec = def.to_spec();
        {
            let spec_configs = spec.configs.as_mut().unwrap();
            for (key, value) in configs {
                spec_configs.set(key.into(), value);
            }
        }
        let module_id = ma.add_module(patch_id.clone(), spec).await.unwrap();

        let probe_def = ma.get_module_definition(TestProbeModule::DEF_NAME).unwrap();
        let probe_id = ma
            .add_module(patch_id.clone(), probe_def.to_spec())
            .await
            .unwrap();
        ma.add_connection(
            &patch_id,
            ConnectionSpec {
                source: module_id.clone(),
                source_handle: PORT_MESSAGES.into(),
                target: probe_id.clone(),
                target_handle: "value".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        let probe_rx = probe_receiver(&ma, &probe_id).await.unwrap();

        (ma, module_id, probe_rx)
    }

    async fn send_to_prompt_module(ma: &ModularAgent, module_id: &str, value: Value) {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        let prompt_module = guard.as_module_mut::<MessagesForPromptModule>().unwrap();
        AsModule::process(
            prompt_module,
            ModuleContext::new(),
            PORT_MESSAGES.to_string(),
            value,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn messages_for_prompt_max_tokens_keeps_newest_and_system() {
        let (ma, module_id, probe_rx) =
            setup_prompt_module(vec![(CONFIG_MAX_TOKENS, Value::integer(10))]).await;

        // system: 4 chars = 1 token; old pair: 20 tokens each; recent
        // user: 2 tokens. Budget 10 fits system + recent user only.
        let input = Value::array(vector![
            Message::system("sys.".to_string()).into(),
            Message::user("x".repeat(80)).into(),
            Message::assistant("y".repeat(80)).into(),
            Message::user("recent q".to_string()).into(),
        ]);
        send_to_prompt_module(&ma, &module_id, input).await;

        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[0].text(), "sys.");
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].text(), "recent q");
    }

    #[tokio::test]
    async fn messages_for_prompt_max_tokens_first_message_is_user() {
        let (ma, module_id, probe_rx) =
            setup_prompt_module(vec![(CONFIG_MAX_TOKENS, Value::integer(5))]).await;

        // The oldest user message (10 tokens) breaks the budget, leaving
        // the selection headed by an assistant message that must be popped.
        let input = Value::array(vector![
            Message::user("a".repeat(40)).into(),
            Message::assistant("bbbb".to_string()).into(),
            Message::user("cccc".to_string()).into(),
        ]);
        send_to_prompt_module(&ma, &module_id, input).await;

        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text(), "cccc");
    }

    #[tokio::test]
    async fn messages_for_prompt_max_tokens_takes_precedence_over_max_size() {
        // max_size alone would trim everything; the generous token budget
        // must win and keep the whole history.
        let (ma, module_id, probe_rx) = setup_prompt_module(vec![
            (CONFIG_MAX_SIZE, Value::integer(1)),
            (CONFIG_MAX_TOKENS, Value::integer(1000)),
        ])
        .await;

        let input = Value::array(vector![
            Message::user("hello".to_string()).into(),
            Message::assistant("world".to_string()).into(),
            Message::user("again".to_string()).into(),
        ]);
        send_to_prompt_module(&ma, &module_id, input).await;

        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "hello");
        assert_eq!(messages[1].text(), "world");
        assert_eq!(messages[2].text(), "again");
    }

    #[tokio::test]
    async fn messages_for_prompt_max_size_counts_image_blocks() {
        // An image tool result has no text, but its base64 payload is sent
        // to the provider, so it must count toward the byte budget.
        let (ma, module_id, probe_rx) =
            setup_prompt_module(vec![(CONFIG_MAX_SIZE, Value::integer(100))]).await;

        let image_result = Message::tool_with_content(
            "screenshot".to_string(),
            MessageContent::Blocks(vec![ContentBlock::Image {
                data: "A".repeat(500),
                mime_type: "image/png".to_string(),
            }]),
        );
        let input = Value::array(vector![
            Message::user("old question".to_string()).into(),
            image_result.into(),
            Message::user("recent q".to_string()).into(),
        ]);
        send_to_prompt_module(&ma, &module_id, input).await;

        // The 500-byte image breaks the 100-byte budget, so only the newest
        // user message survives.
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].text(), "recent q");
    }
}
