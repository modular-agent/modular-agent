use im::{Vector, vector};
use modular_agent_core::{
    AsModule, ContentBlock, Error, Message, MessageContent, ModularAgent, Module, ModuleContext,
    ModuleData, ModuleOutput, ModuleSpec, Result, SavedJournal, SessionEntry, Value, async_trait,
    build_context_with_ids, build_history, estimate_message_tokens, modular_agent,
};

use crate::provider::ModelIdentifier;
use crate::retry::RetryPolicy;
use crate::summarize::{
    SUMMARY_RETRY_BASE_DELAY_MS, SUMMARY_TIMEOUT_SECS, build_summary_prompt, summarize,
};
use crate::trace::request_span;
use tracing::Instrument;

const CATEGORY: &str = "LLM/Message";

const PORT_MESSAGE: &str = "message";
const PORT_MESSAGES: &str = "messages";
const PORT_RESET: &str = "reset";
const PORT_RETRACT: &str = "retract";
const PORT_UNIT: &str = "unit";

const CONFIG_MAX_CONTEXT_TOKENS: &str = "max_context_tokens";
const CONFIG_MAX_MESSAGES: &str = "max_messages";
const CONFIG_MAX_MESSAGE_TOKENS: &str = "max_message_tokens";
const CONFIG_MAX_SIZE: &str = "max_size";
const CONFIG_MAX_TOKENS: &str = "max_tokens";
const CONFIG_MESSAGE: &str = "message";
const CONFIG_NODE_ID: &str = "node_id";
const CONFIG_PREAMBLE: &str = "preamble";
const CONFIG_SUMMARIZE_MODEL: &str = "summarize_model";
const CONFIG_SUMMARY_MAX_TOKENS: &str = "summary_max_tokens";

/// Name of the Messages module's history field, which is the name its
/// journal is saved under: what Message History reads.
const HISTORY_FIELD: &str = "history";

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

/// Append a batch of messages to the history. Only finalized messages are
/// kept; streaming partials are skipped entirely. With
/// `max_message_tokens` > 0, each non-system message is middle-trimmed to
/// that budget before it is stored.
fn append_messages(
    history: &mut SavedJournal<SessionEntry>,
    messages: &[Message],
    max_message_tokens: i64,
) {
    for message in messages {
        if message.streaming {
            continue;
        }
        let message = if max_message_tokens > 0 && message.role != "system" {
            middle_trim(message, max_message_tokens as u64).unwrap_or_else(|| message.clone())
        } else {
            message.clone()
        };
        history.append(SessionEntry::message(message));
    }
}

/// `process()` body of the Messages module: `reset` starts the history
/// over, `retract` takes the last response back, a unit input re-emits the
/// current window, and anything else is appended as messages — emitting the
/// context window only when the arriving message is a user message or tool
/// result.
async fn process_session_input(
    module: &mut MessagesModule,
    ctx: ModuleContext,
    port: String,
    value: Value,
) -> Result<()> {
    if port == PORT_RESET {
        module.history.rotate();
        return module
            .output(ctx, PORT_MESSAGES, Value::array_default())
            .await;
    }

    if port == PORT_RETRACT {
        return retract(module, ctx).await;
    }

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
        append_messages(&mut module.history, head, max_message_tokens);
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
                build_context_with_ids(module.history.entries())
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
        append_messages(&mut module.history, &[anchor], 0);
    } else {
        append_messages(&mut module.history, &in_messages, max_message_tokens);
    }

    match trigger.as_ref().map(|(_, role)| role.as_str()) {
        Some("user") | Some("tool") => emit_window(module, ctx, true).await,
        _ => Ok(()),
    }
}

/// Takes back the response to the latest user message — everything after
/// that message, system messages aside — and emits the window again, which
/// then ends with the user message.
///
/// Only a finished response is taken back: the history has to end with an
/// assistant message that calls no tool. While a response is being made the
/// history ends with the user message, a tool call or a tool result, and
/// what is still on its way would land behind a retraction; nothing is
/// appended or emitted then.
async fn retract(module: &mut MessagesModule, ctx: ModuleContext) -> Result<()> {
    let context = build_context_with_ids(module.history.entries());
    let turns: Vec<_> = context.iter().filter(|(_, m)| m.role != "system").collect();

    let finished = turns.last().is_some_and(|(_, last)| {
        last.role == "assistant"
            && last
                .tool_calls
                .as_ref()
                .is_none_or(|calls| calls.is_empty())
    });
    let Some(user) = turns.iter().rposition(|(_, m)| m.role == "user") else {
        return Ok(());
    };
    // The injected summary is a user message without an entry: a response
    // right behind it has no user message to be made again from.
    if !finished || turns[user].0.is_none() {
        return Ok(());
    }
    let Some((Some(first_retracted_id), _)) = turns.get(user + 1) else {
        return Ok(());
    };

    module
        .history
        .append(SessionEntry::retraction(first_retracted_id.clone()));
    emit_window(module, ctx, false).await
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
/// result but holds no user message to head the window. A system message is
/// pinned wherever it stands, so one at the end does not count as the end.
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
    let last = context.iter().rev().find(|m| m.role != "system")?;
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
/// system message's), the retraction markers before it — what they take
/// back lies before them — plus compaction markers — all of them when the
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
            SessionEntry::Retraction { id, .. } => (i < cut_index).then(|| id.clone()),
        })
        .collect();

    Prunable {
        ids,
        first_kept_entry_id,
    }
}

/// Emits the current context window on `messages`, or nothing when the
/// context does not end with a user message or tool result. With `prune`
/// set and a window budget active, entries outside the window are released:
/// they leave the module's memory, and stay in a history that is saved to a
/// file. With `summarize_model` configured,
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
        build_context_with_ids(module.history.entries())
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

    module
        .output(ctx.clone(), PORT_MESSAGES, Value::array(out))
        .await?;

    if prune && (max_context_tokens > 0 || max_messages > 0) {
        let prunable = prunable_entry_ids(module.history.entries(), &context_ids, &window);
        if prunable.ids.is_empty() {
            return Ok(());
        }
        match &summarize_model_id {
            Some(model_id) => {
                summarize_and_prune(
                    module,
                    &ctx,
                    prunable,
                    &context_ids,
                    model_id,
                    summary_max_tokens,
                )
                .await?;
            }
            None => remove_prunable(module, &prunable.ids),
        }
    }
    Ok(())
}

/// Release pruned entries: the module no longer reads them.
fn remove_prunable(module: &mut MessagesModule, ids: &[String]) {
    module
        .history
        .release(|entry| ids.iter().any(|id| id == entry.id()));
}

/// Fold the history that fell out of the window into the rolling summary,
/// then prune it: previous summary + newly evicted messages → new summary,
/// recorded as a compaction marker so
/// [`build_context`](modular_agent_core::build_context) injects it and a
/// restart replays it. `context_ids` are the entry ids of the context the
/// window was selected over: a retracted message is not among them, and is
/// pruned without being summarized.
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
    context_ids: &[Option<String>],
    model_id: &ModelIdentifier,
    summary_max_tokens: i64,
) -> Result<()> {
    // The latest marker's summary is the incremental baseline; Message
    // entries before its first kept entry are already covered by it and
    // must not be summarized twice.
    let entries = module.history.entries();
    let latest_marker = entries.iter().enumerate().rev().find_map(|(i, e)| match e {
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
            let boundary = entries
                .iter()
                .position(|e| matches!(e, SessionEntry::Message { id, .. } if id == first_kept_id))
                .unwrap_or(marker_index + 1);
            (Some(id.clone()), Some(summary.clone()), boundary)
        }
        None => (None, None, 0),
    };
    let newly_evicted: Vec<Message> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match e {
            SessionEntry::Message { id, message, .. }
                if i >= boundary
                    && prunable.ids.iter().any(|p| p == id)
                    && context_ids.iter().flatten().any(|c| c == id) =>
            {
                Some(message.clone())
            }
            _ => None,
        })
        .collect();

    if newly_evicted.is_empty() {
        // Only marker-hidden history and dead markers are being cleaned;
        // the summary already covers all of it.
        remove_prunable(module, &prunable.ids);
        return Ok(());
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
    let summary = match summarize(module.ma(), ctx, model_id, prompt, retry, cap)
        .instrument(request_span(model_id, false))
        .await
    {
        Ok(summary) => summary,
        Err(Error::Cancelled) => return Ok(()),
        Err(e) => {
            log::warn!("Summarizing evicted history failed; keeping it for the next attempt: {e}");
            return Ok(());
        }
    };

    module
        .history
        .append(SessionEntry::compaction(summary, first_kept_id, None));

    let mut removal = prunable.ids;
    if let Some(id) = marker_id
        && !removal.contains(&id)
    {
        removal.push(id);
    }
    remove_prunable(module, &removal);
    Ok(())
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

/// Accumulate the messages of a conversation and keep them across restarts.
///
/// Received messages are appended to the history of the conversation. The
/// history is saved where the application keeps what its modules save: in a
/// workspace that is a file under `.modular_agent/saved/`, so the
/// conversation goes on after the patch is stopped and started and after
/// the application restarts. The file is only ever appended to: it keeps the
/// whole conversation, whatever the limits below are. A patch without a name
/// has no place to save to, and its history lasts until the patch is closed.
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
/// exceeded. History that fell out of the window is not sent again; the
/// saved file still has it. The limits are soft: the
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
/// not kept — and messages already in the history are not re-trimmed.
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
/// a failed request the evicted history is kept (the history can
/// temporarily exceed the budgets; the emitted window stays bounded) and
/// the next eviction retries, covering it along with anything evicted
/// since. An unparsable `summarize_model` disables summarization with a
/// warning, and history leaves the window unsummarized. In the saved file
/// the marker is appended after the messages it summarizes, which stay in
/// the file; a restart resumes from the last marker and does not summarize
/// them again.
///
/// An input on `reset` starts a new conversation: the history is empty from
/// then on, after a restart as well, and an empty array is emitted on
/// `messages`. In a workspace the conversation so far stays in its file and
/// the new one gets a file of its own.
///
/// An input on `retract` takes back the response to the latest user message
/// — the assistant's answer together with the tool calls and tool results
/// that led to it — and emits the context again, now ending with that user
/// message, so a downstream Chat module makes the response again. The
/// retracted messages stay in the saved file, marked as taken back; they are
/// not sent again, after a restart either, and are not summarized. A system
/// message that arrived after the response is kept. Only a finished response
/// is taken back: while one is being made — the history ends with the user
/// message, a tool call or a tool result — `retract` does nothing, and
/// neither does it when there is no response to a user message. To make a
/// response again after a failed one, send a unit value to `message`.
///
/// A copy made for an instance of the patch (the modules between Enter
/// Instance and Exit Instance) has a history of its own. To keep one
/// conversation per chat thread, make the thread id the key of an Enter
/// Instance: the same key goes on with its conversation after a restart. In
/// an instance made for a single call (Custom Tool's `per_call`) the history
/// starts empty each time and is not saved. Two Messages modules never share
/// a history.
///
/// Patches saved before histories were saved this way carried the history in
/// a hidden `messages` config. On the first start it is imported once (only
/// if the history has no messages yet); the stale config key is dropped
/// afterwards.
///
/// # Ports
/// - Input `message`: Message or array of messages to append. The context
///   window is emitted only when the last non-streaming message is a user
///   message or tool result. A unit value re-emits the current window
///   without appending — and emits nothing when the context does not end
///   with a user message or tool result
/// - Input `reset`: Start a new conversation and emit an empty array
/// - Input `retract`: Any value; take back the last response and emit the
///   context window again. Nothing happens while a response is being made
/// - Output `messages`: Prompt-ready context window as an array of messages
///
/// # Configuration
/// - `max_context_tokens`: Estimated-token budget for the emitted window;
///   history outside the window is not sent again. 0 disables the limit
///   (default: 0)
/// - `max_messages`: Maximum number of emitted messages, counting the
///   system message and an injected compaction summary; history outside the
///   window is not sent again. 0 disables the limit (default: 0)
/// - `max_message_tokens`: Estimated-token cap for each arriving non-system
///   message; the middle of an oversized message is cut before it is
///   stored. 0 disables the cap (default: 0)
/// - `summarize_model`: Provider-prefixed model (e.g. "openai/gpt-6-luna")
///   that folds history leaving the window into a rolling summary. Empty:
///   it leaves the window unsummarized (default: "")
/// - `summary_max_tokens`: Approximate token bound for the rolling summary,
///   passed as prompt guidance and as the request's output-token cap.
///   0: no bound (default: 0)
///
/// # Provider Configuration
/// With `summarize_model` set, the summary request uses the same `models.json`
/// providers (endpoints and API keys) as the `Chat` module.
#[modular_agent(
    title="Messages",
    category=CATEGORY,
    inputs=[PORT_MESSAGE, PORT_RESET, PORT_RETRACT],
    outputs=[PORT_MESSAGES],
    integer_config(name=CONFIG_MAX_CONTEXT_TOKENS),
    integer_config(name=CONFIG_MAX_MESSAGES),
    integer_config(name=CONFIG_MAX_MESSAGE_TOKENS),
    string_config(name=CONFIG_SUMMARIZE_MODEL, default=""),
    integer_config(name=CONFIG_SUMMARY_MAX_TOKENS, detail),
    hint(width = 2, height = 1),
)]
pub struct MessagesModule {
    data: ModuleData,

    /// The conversation: the entries the context is built from. The ones
    /// that fell out of the window are released.
    history: SavedJournal<SessionEntry>,

    /// History read from the stale `_messages` config, imported once on the
    /// first `start()`.
    pending_import: Option<Vec<Message>>,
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
            history: SavedJournal::new(),
            pending_import,
        })
    }

    async fn start(&mut self) -> Result<()> {
        // One-way migration of the pre-session `messages` config.
        if let Some(imported) = self.pending_import.take() {
            let has_messages = self
                .history
                .entries()
                .iter()
                .any(|e| matches!(e, SessionEntry::Message { .. }));
            if has_messages {
                log::warn!(
                    "Skipping legacy `messages` history import ({} messages): \
                     the history already has messages",
                    imported.len()
                );
            } else {
                for message in imported.into_iter().filter(|m| !m.streaming) {
                    self.history.append(SessionEntry::message(message));
                }
            }
        }

        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        process_session_input(self, ctx, port, value).await
    }
}

/// Read the whole conversation a Messages module has saved.
///
/// On any input, the messages of the conversation are emitted as one array,
/// oldest first: all of them, including the ones the Messages module no
/// longer sends because they fell out of its limits or were folded into a
/// summary. Messages taken back with `retract` are left out, and so is the
/// injected summary. Use it to show a conversation without sending a
/// message: right after the patch starts, for example, by wiring an On Start
/// module to the input.
///
/// The Messages module is named by its node id. The conversation read is the
/// one of the instance this module is in. Placed between the same Enter
/// Instance and Exit Instance as the Messages module, it reads the
/// conversation of the key its input arrived with. Placed outside them, it
/// reads the conversation of a Messages module that is outside them too.
/// Only the current conversation is read, not the ones before a `reset`.
///
/// The messages come from where the application saves them, so the array is
/// empty when nothing is saved: in a patch without a name, in an instance
/// made for a single call, and for a node id that is not a Messages module
/// of this patch. An application that does not save to files keeps only the
/// messages still within the limits of the Messages module.
///
/// # Ports
/// - Input `unit`: Any value; emits the conversation
/// - Output `messages`: Array of all messages of the conversation
///
/// # Configuration
/// - `node_id`: Node id of the Messages module to read: the `id` the module
///   has in the patch file. An empty value is an error
#[modular_agent(
    title="Message History",
    category=CATEGORY,
    inputs=[PORT_UNIT],
    outputs=[PORT_MESSAGES],
    string_config(name=CONFIG_NODE_ID),
    hint(width = 2, height = 1),
)]
pub struct MessageHistoryModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MessageHistoryModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let node_id = self.configs()?.get_string_or_default(CONFIG_NODE_ID);
        if node_id.is_empty() {
            return Err(Error::InvalidConfig("node_id is not set".to_string()));
        }
        let entries: Vec<SessionEntry> = self.ma().read_saved_journal(
            self.patch_id(),
            &node_id,
            self.instance(),
            HISTORY_FIELD,
        )?;
        let messages = build_history(&entries).into_iter().map(Value::from);
        self.output(ctx, PORT_MESSAGES, Value::array(messages.collect()))
            .await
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
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use im::hashmap;
    use modular_agent_core::test_utils::{ProbeReceiver, TestProbeModule, probe_receiver};
    use modular_agent_core::{
        ChannelKey, ConnectionSpec, DirSavedStore, ModuleStatus, SavedInstance, ToolCall,
        ToolCallFunction,
    };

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

    /// Name of the patch the tests build. A patch without one saves nothing.
    const PATCH: &str = "Chat";

    /// Node id of the Messages module: the same every time a test builds the
    /// patch, as it is every time a patch file is loaded.
    const NODE: &str = "messages";

    /// A `ModularAgent` that saves to `dir`, or in memory for `None`.
    async fn init(dir: Option<&Path>) -> ModularAgent {
        let ma = ModularAgent::init().unwrap();
        ma.ready().await.unwrap();
        if let Some(dir) = dir {
            ma.set_saved_store(Arc::new(DirSavedStore::new(dir)));
        }
        ma
    }

    async fn add_messages_module(
        ma: &ModularAgent,
        patch_id: &str,
        configs: Vec<(&str, Value)>,
    ) -> String {
        let def = ma.get_module_definition(MessagesModule::DEF_NAME).unwrap();
        let mut spec = def.to_spec();
        spec.node_id = NODE.to_string();
        for (key, value) in configs {
            spec.configs.as_mut().unwrap().set(key.into(), value);
        }
        ma.add_module(patch_id.to_string(), spec).await.unwrap()
    }

    /// Put a Messages module (configured via `configs`) whose `messages`
    /// port feeds a probe into the patch, and start the patch.
    async fn start_messages_patch(
        ma: &ModularAgent,
        patch_id: &str,
        configs: Vec<(&str, Value)>,
    ) -> (String, ProbeReceiver) {
        let patch_id = patch_id.to_string();
        let module_id = add_messages_module(ma, &patch_id, configs).await;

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
        wait_until_started(ma, &module_id).await;
        let probe_rx = probe_receiver(ma, &probe_id).await.unwrap();

        (module_id, probe_rx)
    }

    /// Build a running patch with a Messages module (configured via
    /// `configs`) whose `messages` port feeds a probe. The history is saved
    /// to `dir`, or in memory for `None`.
    async fn setup_messages_module_in(
        dir: Option<&Path>,
        configs: Vec<(&str, Value)>,
    ) -> (ModularAgent, String, String, ProbeReceiver) {
        let ma = init(dir).await;
        let patch_id = ma.new_patch_with_name(PATCH.to_string()).unwrap();
        let (module_id, probe_rx) = start_messages_patch(&ma, &patch_id, configs).await;
        (ma, patch_id, module_id, probe_rx)
    }

    async fn setup_messages_module(
        configs: Vec<(&str, Value)>,
    ) -> (ModularAgent, String, String, ProbeReceiver) {
        setup_messages_module_in(None, configs).await
    }

    async fn send(ma: &ModularAgent, module_id: &str, port: &str, value: Value) {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        // Through `Module`, as the module loop calls it: that is what writes
        // the history once the call returns.
        guard
            .process(ModuleContext::new(), port.to_string(), value)
            .await
            .unwrap();
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(|m| m.text()).collect()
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

    /// What [`saved_texts`] shows for a retraction marker.
    const RETRACTION: &str = "[retraction]";

    /// What the history file of `instance` (`primary`, or `key/<key>`) has
    /// in generation `generation`: the text of each message, the summary of
    /// each compaction marker the way a window shows it, and [`RETRACTION`]
    /// for a retraction marker.
    fn saved_texts(dir: &Path, instance: &str, generation: u64) -> Vec<String> {
        let path = dir.join(format!(
            "{PATCH}/{NODE}/{instance}/history.{generation}.jsonl"
        ));
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| match serde_json::from_str(line).unwrap() {
                SessionEntry::Message { message, .. } => message.text(),
                SessionEntry::Compaction { summary, .. } => format!("{SUMMARY_PREFIX}{summary}"),
                SessionEntry::Retraction { .. } => RETRACTION.to_string(),
            })
            .collect()
    }

    #[tokio::test]
    async fn messages_module_saves_only_finalized_messages() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;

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
        assert_eq!(saved_texts(dir.path(), "primary", 0), ["Hello"]);

        // A user arrival emits; the leading assistant cannot head the
        // window, so only the user message appears — but with no limits set
        // nothing is released.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("q".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["q"]);
        assert_eq!(saved_texts(dir.path(), "primary", 0), ["Hello", "q"]);
    }

    #[tokio::test]
    async fn messages_module_reset_starts_over_and_leaves_the_file_so_far() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("hello".to_string()).into(),
        )
        .await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 1);

        send(&ma, &module_id, PORT_RESET, Value::unit()).await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 0);
        ma.quit();

        // The reset holds after a restart, with nothing appended since.
        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("next".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["next"]);

        assert_eq!(saved_texts(dir.path(), "primary", 0), ["hello"]);
        assert_eq!(saved_texts(dir.path(), "primary", 1), ["next"]);
    }

    #[tokio::test]
    async fn messages_module_goes_on_with_the_saved_history_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("a".to_string()).into(),
        )
        .await;
        recv_messages(&probe_rx).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("b".to_string()).into(),
        )
        .await;
        ma.quit();

        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;

        // The history read back ends with an assistant message, so a unit
        // input emits nothing.
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        // The next user message extends it and emits all of it.
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("c".to_string()).into(),
        )
        .await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["a", "b", "c"]);
        assert_eq!(saved_texts(dir.path(), "primary", 0), ["a", "b", "c"]);
    }

    /// An assistant message that calls a tool.
    fn calling(text: &str) -> Message {
        let mut message = Message::assistant(text.to_string());
        message.tool_calls = Some(vector![ToolCall {
            function: ToolCallFunction {
                name: "t".to_string(),
                parameters: serde_json::json!({}),
                id: None,
                parse_error: None,
            },
        }]);
        message
    }

    /// How many entries of the history the module holds.
    async fn held_entries(ma: &ModularAgent, module_id: &str) -> usize {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        let target = guard.as_module_mut::<MessagesModule>().unwrap();
        target.history.entries().len()
    }

    #[tokio::test]
    async fn messages_module_retract_takes_the_response_back_and_emits_again() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;

        send(&ma, &module_id, PORT_MESSAGE, plain("user", "q").into()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["q"]);
        send(&ma, &module_id, PORT_MESSAGE, calling("call").into()).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("tool", "result").into(),
        )
        .await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["q", "call", "result"]
        );
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("assistant", "first").into(),
        )
        .await;

        // The whole response goes, tool exchange included, and the window
        // ends with the user message again.
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["q"]);
        assert_eq!(
            saved_texts(dir.path(), "primary", 0),
            ["q", "call", "result", "first", RETRACTION]
        );

        // Nothing is left to take back until the next response is in.
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("assistant", "second").into(),
        )
        .await;
        ma.quit();

        // The retracted response stays out after a restart.
        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;
        send(&ma, &module_id, PORT_MESSAGE, plain("user", "next").into()).await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["q", "second", "next"]
        );
        assert_eq!(
            saved_texts(dir.path(), "primary", 0),
            ["q", "call", "result", "first", RETRACTION, "second", "next"]
        );
    }

    #[tokio::test]
    async fn messages_module_retract_does_nothing_while_a_response_is_being_made() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, module_id, probe_rx) =
            setup_messages_module_in(Some(dir.path()), vec![]).await;

        // An empty history, then a response that answers no user message.
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_no_emit(&probe_rx).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("assistant", "hello").into(),
        )
        .await;
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        // The history ends with the user message, the tool call and the
        // tool result in turn.
        send(&ma, &module_id, PORT_MESSAGE, plain("user", "q").into()).await;
        recv_messages(&probe_rx).await;
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        send(&ma, &module_id, PORT_MESSAGE, calling("call").into()).await;
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("tool", "result").into(),
        )
        .await;
        recv_messages(&probe_rx).await;
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_no_emit(&probe_rx).await;

        assert_eq!(
            saved_texts(dir.path(), "primary", 0),
            ["hello", "q", "call", "result"]
        );
    }

    #[tokio::test]
    async fn messages_module_retract_keeps_a_system_message_that_came_after() {
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_module(vec![]).await;

        send(&ma, &module_id, PORT_MESSAGE, plain("user", "q").into()).await;
        recv_messages(&probe_rx).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("assistant", "a").into(),
        )
        .await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("system", "new prompt").into(),
        )
        .await;

        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["new prompt", "q"]);
    }

    /// Put a Message History module that reads the node `node_id`, and a
    /// probe on its output, into the patch. Returns the ids of both.
    async fn add_history_module(
        ma: &ModularAgent,
        patch_id: &str,
        node_id: &str,
    ) -> (String, String) {
        let history = add_module_with(
            ma,
            patch_id,
            MessageHistoryModule::DEF_NAME,
            vec![(CONFIG_NODE_ID, Value::string(node_id))],
        )
        .await;
        let probe = add_module_with(ma, patch_id, TestProbeModule::DEF_NAME, vec![]).await;
        ma.add_connection(
            patch_id,
            ConnectionSpec {
                source: history.clone(),
                source_handle: PORT_MESSAGES.into(),
                target: probe.clone(),
                target_handle: "value".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (history, probe)
    }

    /// What Message History emits for a conversation that outgrew its
    /// window, with a retracted response in it. The history is saved to
    /// `dir`, or in memory for `None`.
    async fn history_of_a_limited_window(dir: Option<&Path>) -> Vec<String> {
        let ma = init(dir).await;
        let patch_id = ma.new_patch_with_name(PATCH.to_string()).unwrap();
        let (history_id, history_probe) = add_history_module(&ma, &patch_id, NODE).await;
        let (module_id, probe_rx) = start_messages_patch(
            &ma,
            &patch_id,
            vec![(CONFIG_MAX_MESSAGES, Value::integer(2))],
        )
        .await;
        wait_until_started(&ma, &history_id).await;
        let history_rx = probe_receiver(&ma, &history_probe).await.unwrap();

        send(&ma, &module_id, PORT_MESSAGE, plain("user", "u1").into()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["u1"]);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("assistant", "a1").into(),
        )
        .await;
        // The first exchange leaves the window.
        send(&ma, &module_id, PORT_MESSAGE, plain("user", "u2").into()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["u2"]);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("assistant", "a2").into(),
        )
        .await;
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["u2"]);
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            plain("assistant", "a3").into(),
        )
        .await;
        // The second leaves it too, with the retracted response and its
        // marker.
        send(&ma, &module_id, PORT_MESSAGE, plain("user", "u3").into()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["u3"]);
        assert_eq!(held_entries(&ma, &module_id).await, 1);

        send(&ma, &history_id, PORT_UNIT, Value::unit()).await;
        texts(&recv_messages(&history_rx).await)
    }

    #[tokio::test]
    async fn message_history_has_what_left_the_window_and_not_what_was_retracted() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            history_of_a_limited_window(Some(dir.path())).await,
            ["u1", "a1", "u2", "a3", "u3"]
        );
        // A store in memory keeps only what the Messages module holds.
        assert_eq!(history_of_a_limited_window(None).await, ["u3"]);
    }

    #[tokio::test]
    async fn message_history_is_empty_where_nothing_is_saved() {
        let ma = init(None).await;
        // A patch without a name saves nothing.
        let patch_id = ma.new_patch().unwrap();
        let (history_id, history_probe) = add_history_module(&ma, &patch_id, NODE).await;
        let (unset_id, _) = add_history_module(&ma, &patch_id, "").await;
        let (module_id, probe_rx) = start_messages_patch(&ma, &patch_id, vec![]).await;
        wait_until_started(&ma, &history_id).await;
        let history_rx = probe_receiver(&ma, &history_probe).await.unwrap();

        send(&ma, &module_id, PORT_MESSAGE, plain("user", "q").into()).await;
        recv_messages(&probe_rx).await;
        send(&ma, &history_id, PORT_UNIT, Value::unit()).await;
        assert!(recv_messages(&history_rx).await.is_empty());

        let unset = ma.get_module(&unset_id).unwrap();
        let result = unset
            .lock()
            .await
            .process(ModuleContext::new(), PORT_UNIT.to_string(), Value::unit())
            .await;
        assert!(matches!(result, Err(Error::InvalidConfig(_))));
    }

    #[tokio::test]
    async fn messages_module_of_a_patch_without_a_name_saves_once_the_patch_has_one() {
        let dir = tempfile::tempdir().unwrap();
        let ma = init(Some(dir.path())).await;
        let patch_id = ma.new_patch().unwrap();
        let (module_id, probe_rx) = start_messages_patch(&ma, &patch_id, vec![]).await;

        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("a".to_string()).into(),
        )
        .await;
        recv_messages(&probe_rx).await;
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());

        // Nothing was saved, and the module has the history all the same.
        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["a"]);

        ma.rename_patch(&patch_id, PATCH.to_string()).await.unwrap();
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::user("b".to_string()).into(),
        )
        .await;
        recv_messages(&probe_rx).await;
        assert_eq!(saved_texts(dir.path(), "primary", 0), ["a", "b"]);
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

    /// Build a running patch whose Messages module is copied for each
    /// instance: ExtIn -> Enter Instance -> Messages -> Exit Instance ->
    /// probe. The histories are saved to `dir`, or in memory for `None`.
    /// Returns the patch, the Messages module of the primary instance and
    /// the probe's receiver.
    async fn setup_messages_in_instances(
        dir: Option<&Path>,
    ) -> (ModularAgent, String, String, ProbeReceiver) {
        let ma = init(dir).await;

        let patch_id = ma.new_patch_with_name(PATCH.to_string()).unwrap();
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
        let module_id = add_messages_module(&ma, &patch_id, vec![]).await;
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
        wait_until_patch_started(&ma, &patch_id).await;
        let probe_rx = probe_receiver(&ma, &probe_id).await.unwrap();

        (ma, patch_id, module_id, probe_rx)
    }

    async fn wait_until_patch_started(ma: &ModularAgent, patch_id: &str) {
        for module in ma.get_patch_spec(patch_id).await.unwrap().modules {
            wait_until_started(ma, &module.id).await;
        }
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

    fn thread(key: &str) -> SavedInstance {
        SavedInstance::Key(key.to_string())
    }

    #[tokio::test]
    async fn messages_module_keeps_a_history_for_each_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, _patch_id, _module_id, probe_rx) =
            setup_messages_in_instances(Some(dir.path())).await;

        say(&ma, "a", "from a").await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["from a"]);
        say(&ma, "b", "from b").await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["from b"]);
        say(&ma, "a", "more from a").await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["from a", "more from a"]
        );

        assert_eq!(
            saved_texts(dir.path(), "key/a", 0),
            ["from a", "more from a"]
        );
        assert_eq!(saved_texts(dir.path(), "key/b", 0), ["from b"]);
        // The conversations are what was saved for the node: the module of
        // the primary instance took no message.
        assert_eq!(
            ma.saved_instances(PATCH, NODE).unwrap(),
            [thread("a"), thread("b")]
        );
    }

    #[tokio::test]
    async fn messages_module_goes_on_with_the_history_of_an_instance_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();

        let (ma, _patch_id, _module_id, probe_rx) =
            setup_messages_in_instances(Some(dir.path())).await;
        say(&ma, "a", "from a").await;
        recv_messages(&probe_rx).await;
        say(&ma, "b", "from b").await;
        recv_messages(&probe_rx).await;
        ma.quit();

        let (ma, _patch_id, _module_id, probe_rx) =
            setup_messages_in_instances(Some(dir.path())).await;
        say(&ma, "a", "back in a").await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["from a", "back in a"]
        );
    }

    #[tokio::test]
    async fn messages_module_reset_in_an_instance_holds_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();

        let (ma, patch_id, module_id, probe_rx) =
            setup_messages_in_instances(Some(dir.path())).await;
        say(&ma, "a", "from a").await;
        recv_messages(&probe_rx).await;
        say(&ma, "b", "from b").await;
        recv_messages(&probe_rx).await;
        let copy = copies_of(&ma, &patch_id, &module_id).await.remove(0);
        send(&ma, &copy, PORT_RESET, Value::unit()).await;
        assert_eq!(recv_messages(&probe_rx).await.len(), 0);
        ma.quit();

        let (ma, _patch_id, _module_id, probe_rx) =
            setup_messages_in_instances(Some(dir.path())).await;
        say(&ma, "a", "back in a").await;
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["back in a"]);
        say(&ma, "b", "back in b").await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["from b", "back in b"]
        );
    }

    #[tokio::test]
    async fn messages_module_goes_on_with_the_history_of_an_instance_after_the_patch_stops() {
        // Stopping the patch releases the instance: the copy that takes the
        // next message is a new one.
        let (ma, patch_id, _module_id, probe_rx) = setup_messages_in_instances(None).await;
        say(&ma, "a", "from a").await;
        recv_messages(&probe_rx).await;

        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_patch_started(&ma, &patch_id).await;
        say(&ma, "a", "back in a").await;
        assert_eq!(
            texts(&recv_messages(&probe_rx).await),
            ["from a", "back in a"]
        );
    }

    #[tokio::test]
    async fn messages_module_saves_nothing_for_a_scoped_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, patch_id, module_id, _probe_rx) =
            setup_messages_in_instances(Some(dir.path())).await;

        let _instance = ma.create_scoped_instance(&patch_id).await.unwrap();
        let copy = copies_of(&ma, &patch_id, &module_id).await.remove(0);
        wait_until_started(&ma, &copy).await;
        send(
            &ma,
            &copy,
            PORT_MESSAGE,
            Message::user("once".to_string()).into(),
        )
        .await;

        assert_eq!(entry_stats(&ma, &copy).await, (1, 0, None));
        assert!(ma.saved_instances(PATCH, NODE).unwrap().is_empty());
    }

    #[tokio::test]
    async fn message_history_reads_the_conversation_of_its_own_instance() {
        const ASK: &str = "ask";

        let (ma, patch_id, _module_id, probe_rx) = setup_messages_in_instances(None).await;

        // ExtIn -> Enter Instance -> Message History -> Exit Instance ->
        // probe, next to the Messages module and keyed the same way.
        ma.stop_patch(&patch_id).await.unwrap();
        let ext_in = add_module_with(
            &ma,
            &patch_id,
            EXT_IN_DEF,
            vec![("name", Value::string(ASK))],
        )
        .await;
        let enter = add_module_with(
            &ma,
            &patch_id,
            ENTER_DEF,
            vec![("key", Value::string(THREAD))],
        )
        .await;
        let history = add_module_with(
            &ma,
            &patch_id,
            MessageHistoryModule::DEF_NAME,
            vec![(CONFIG_NODE_ID, Value::string(NODE))],
        )
        .await;
        let exit = add_module_with(&ma, &patch_id, EXIT_DEF, vec![]).await;
        let probe_id = add_module_with(&ma, &patch_id, TestProbeModule::DEF_NAME, vec![]).await;
        for (source, source_handle, target, target_handle) in [
            (&ext_in, "value", &enter, "value"),
            (&enter, "value", &history, PORT_UNIT),
            (&history, PORT_MESSAGES, &exit, "value"),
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
        wait_until_patch_started(&ma, &patch_id).await;
        let history_rx = probe_receiver(&ma, &probe_id).await.unwrap();

        say(&ma, "a", "from a").await;
        recv_messages(&probe_rx).await;
        say(&ma, "b", "from b").await;
        recv_messages(&probe_rx).await;
        say(&ma, "a", "more from a").await;
        recv_messages(&probe_rx).await;

        // The Messages module writes its history after it has emitted the
        // window awaited above, so ask until the answer has it.
        let history_of = async |thread: &str, expected: &[&str]| {
            for _ in 0..100 {
                let value = Value::from_json(serde_json::json!({ (THREAD): thread }));
                ma.write_channel(
                    &ChannelKey::global(ASK),
                    ModuleContext::new(),
                    value.unwrap(),
                )
                .await;
                if texts(&recv_messages(&history_rx).await) == expected {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the history of {thread} never was {expected:?}");
        };
        history_of("a", &["from a", "more from a"]).await;
        history_of("b", &["from b"]).await;
        // An instance nothing was said in has an empty conversation.
        history_of("c", &[]).await;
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
        let (ma, patch_id, module_id, probe_rx) =
            setup_messages_module(vec![(STALE_CONFIG_MESSAGES, old_messages)]).await;

        // The old history was imported: a user arrival emits it in full.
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

        // A stop()/start() cycle must not import again; the history is
        // read back from what was saved.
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
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_module(vec![]).await;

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
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_module(vec![]).await;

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
        let (ma, _patch_id, module_id, probe_rx) =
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
        let (ma, patch_id, module_id, probe_rx) =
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

        // The old pair left the store too: a restart reads back only the
        // surviving window.
        ma.stop_patch(&patch_id).await.unwrap();
        ma.start_patch(&patch_id).await.unwrap();
        wait_until_started(&ma, &module_id).await;
        assert_eq!(entry_stats(&ma, &module_id).await, (1, 0, None));
        send(&ma, &module_id, PORT_MESSAGE, Value::unit()).await;
        let messages = recv_messages(&probe_rx).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "zzzzzzzz");
    }

    #[tokio::test]
    async fn messages_module_max_messages_counts_system_message() {
        let (ma, _patch_id, module_id, probe_rx) =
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
        let (ma, _patch_id, module_id, probe_rx) =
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
        let (ma, _patch_id, module_id, probe_rx) =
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
        let (ma, patch_id, module_id, probe_rx) =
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
            .history
            .entries()
            .iter()
            .find_map(|e| match e {
                SessionEntry::Message { id, message, .. } if message.text() == first_kept_text => {
                    Some(id.clone())
                }
                _ => None,
            })
            .unwrap();
        target.history.append(SessionEntry::compaction(
            summary.to_string(),
            first_kept_id,
            None,
        ));
    }

    #[tokio::test]
    async fn messages_module_prunes_hidden_history_but_keeps_live_marker() {
        let (ma, patch_id, module_id, probe_rx) =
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
        let (ma, patch_id, module_id, probe_rx) =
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
    async fn messages_module_file_keeps_history_that_left_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let (ma, patch_id, module_id, probe_rx) = setup_messages_module_in(
            Some(dir.path()),
            vec![(CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15))],
        )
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

        assert_eq!(saved_texts(dir.path(), "primary", 0).len(), 3);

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
        assert_eq!(saved_texts(dir.path(), "primary", 0).len(), 5);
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

    /// (message entries, compaction entries, latest summary) of the history
    /// the module holds.
    async fn entry_stats(ma: &ModularAgent, module_id: &str) -> (usize, usize, Option<String>) {
        let module = ma.get_module(module_id).unwrap();
        let mut guard = module.lock().await;
        let target = guard.as_module_mut::<MessagesModule>().unwrap();
        let mut messages = 0;
        let mut markers = 0;
        let mut summary = None;
        for entry in target.history.entries() {
            match entry {
                SessionEntry::Message { .. } => messages += 1,
                SessionEntry::Compaction { summary: s, .. } => {
                    markers += 1;
                    summary = Some(s.clone());
                }
                SessionEntry::Retraction { .. } => {}
            }
        }
        (messages, markers, summary)
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn messages_module_summarizes_evicted_history_incrementally() {
        let (url, mut request_rx) = spawn_mock_openai(vec![Ok("SUM"), Ok("SUM2")]).await;
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_module(vec![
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
    async fn messages_module_does_not_summarize_a_retracted_response() {
        let (url, mut request_rx) = spawn_mock_openai(vec![Ok("SUM")]).await;
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_module(vec![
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
        recv_messages(&probe_rx).await;
        send(
            &ma,
            &module_id,
            PORT_MESSAGE,
            Message::assistant("r".repeat(40)).into(),
        )
        .await;
        send(&ma, &module_id, PORT_RETRACT, Value::unit()).await;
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
        assert_eq!(texts(&recv_messages(&probe_rx).await), ["zzzzzzzz"]);

        let prompt = request_prompt(&request_rx.recv().await.unwrap());
        assert!(prompt.contains(&"y".repeat(40)));
        assert!(!prompt.contains(&"r".repeat(40)));

        // The retracted response and its marker left with the rest: the
        // latest user message and the summary's marker remain.
        assert_eq!(
            entry_stats(&ma, &module_id).await,
            (1, 1, Some("SUM".to_string()))
        );
        assert_eq!(held_entries(&ma, &module_id).await, 2);
    }

    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn messages_module_keeps_history_when_summarize_fails() {
        let (url, _request_rx) = spawn_mock_openai(vec![Err(()), Ok("SUM")]).await;
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_module(vec![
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
        let (ma, _patch_id, module_id, probe_rx) = setup_messages_module(vec![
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
        let (ma, patch_id, module_id, probe_rx) = setup_messages_module_in(
            Some(dir.path()),
            vec![
                (CONFIG_MAX_CONTEXT_TOKENS, Value::integer(15)),
                (
                    CONFIG_SUMMARIZE_MODEL,
                    Value::string(mock_openai_model(&url)),
                ),
            ],
        )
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
        let saved = saved_texts(dir.path(), "primary", 0);
        assert_eq!(saved.len(), 4);
        assert_eq!(saved[3], format!("{SUMMARY_PREFIX}SUM"));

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
        let saved = saved_texts(dir.path(), "primary", 0);
        assert_eq!(saved.len(), 7);
        assert_eq!(saved[6], format!("{SUMMARY_PREFIX}SUM2"));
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

        // A system message at the end is not the tail.
        let context = [plain("user", "u"), plain("system", "s")];
        let window = select_window(&context, 0, 0, false).unwrap();
        assert_eq!((window.cut, window.pinned_system), (0, Some(1)));
        let context = [
            plain("user", "u"),
            plain("assistant", "a"),
            plain("system", "s"),
        ];
        assert!(select_window(&context, 0, 0, false).is_none());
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
