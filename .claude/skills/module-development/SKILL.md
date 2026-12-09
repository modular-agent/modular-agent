---
name: module-development
description: Modular Agent development reference — the #[modular_agent] macro, AsModule trait and lifecycle, doc-comment rules for module descriptions, UI hints, config types and access, Error handling, and the DB connection caching pattern. Use when writing, modifying, or reviewing modules in this workspace.
---

# Module Development

All modules use the `#[modular_agent]` macro from `modular-agent-core`:

```rust
use modular_agent_core::{
    ModularAgent, ModuleContext, ModuleData, Error, ModuleSpec, Value, AsModule,
    modular_agent, async_trait,
};

// Port name constants
const PORT_INPUT: &str = "input";
const PORT_OUTPUT: &str = "output";

#[modular_agent(
    title = "My Module",
    category = "Category/Subcategory",
    inputs = [PORT_INPUT],
    outputs = [PORT_OUTPUT],
    string_config(name = "param", default = "value"),
    integer_config(name = "count", default = 10),
    boolean_config(name = "enabled", default = true),
)]
struct MyModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MyModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self, Error> {
        Ok(Self { data: ModuleData::new(ma, id, spec) })
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<(), Error> {
        // Process input and emit output
        self.output(ctx, PORT_OUTPUT.into(), result).await
    }
}
```

Conventions: port names as `static` constants at module top; `Arc<Mutex<T>>` for shared
mutable state; prefer `async fn` over manual Future.

## Description from Doc Comments

- `///` doc comments on the struct automatically become `ModuleDefinition::description`; no need to use `description = "..."` in the macro attribute.
- Explicit `description = "..."` overrides the doc comment when both are present.
- Struct doc comments are **user-facing documentation**, rendered as-is in the UI (markdown-rendered in the desktop inspector and Settings → Module screens). Write them for the person wiring up the workflow, not for the person maintaining the code.

All modules should have doc comments following this structure:

```rust
/// One-line summary of the module.
///
/// Detailed description: behavior, features, edge cases, error conditions.
///
/// # Ports
/// - Input `message`: Description
/// - Output `response`: Description
///
/// # Configuration
/// - `model`: Description (default: "value")
/// - `stream`: Description
///
/// # Global Configuration
/// - `api_key`: Description
/// - `api_base`: Description
///
/// # Example
/// Given input `["a", "b"]` with separator `","`, outputs `"a,b"`.
```

**Rules:**

- `# Ports`: Required when the module has input/output ports
- `# Configuration`: Required when the module has configs
- `# Global Configuration`: Required when the module uses `custom_global_config` / `string_global_config`
- `# Example`: Recommended when input/output transformation is non-trivial (optional)
- Edge cases and error conditions: Document in the detailed description when behavior is non-obvious
- External dependencies (API tokens, etc.): Document in `# Global Configuration` or a dedicated section
- Implementation notes do not belong in doc comments — no internal type/function references, no "why the code is written this way". Put those in `//` comments or on the `impl` block side
- Refer to configs and ports by their user-visible names (`sep`, `input`), never by the Rust constant names (`CONFIG_SEP`, `PORT_INPUT`)

**Reference implementations:** `ResponsesModule` (`crates/modular-agent-llm/src/responses.rs`), `SlackPostModule` (`modular-agent-slack/src/modules.rs`)

## Description i18n Policy

Policy only — not implemented yet. Do not restructure descriptions in anticipation of it.

- English descriptions live in code doc comments and are the single source of truth. English text is never moved out into separate files.
- Translations will ship as package-bundled `locales/<lang>.json` catalogs (module name → title / description / config descriptions), resolved by core as an overlay in `get_module_definitions`. The `ModuleDefinition` data model is unchanged; untranslated keys fall back to English.
- A catalog format (same shape as Node-RED / VS Code extensions) rather than per-module markdown files, because the translation targets include `title` and config descriptions, not just `description`.

## Sharing

A patch can have frames, and a frame can run as several instances. The modules in a
frame are copied for each of its instances; the modules in no frame exist once. Whether
a node is copied is up to where the patch author puts it, so most module types say
nothing. A type that must exist once says so:

```rust
#[modular_agent(
    title = "Watch Directory",
    category = CATEGORY,
    shared,
)]
```

The flag is about where a flow goes, not about saving resources:

- `shared` — a node exists once in its patch and cannot be put into a frame. For a type
  that starts flows from outside events (a file watcher, a microphone, a listener): a
  copy per instance would handle every event once per instance. Also for a type whose
  node is itself a process-wide endpoint, so that a copy has no meaning: one that
  registers under a process-wide name (Custom Tool, External In / Out). A patch author
  connects it to the modules in a frame; the frame's `key` says which instance each of
  its values goes to.
- Not for a type that only holds something expensive or exclusive: a connection, a
  client, a device, a model. Keep that in core's resources, keyed by its configuration
  (see "DB connection caching") and let the nodes be copied; every node, in any patch,
  then uses the one resource.

A value that enters a frame without the key the frame asks for is not delivered there,
and the `output()` that sent it returns an error. Return it from `process()`: it then
leaves on the module's `err` port.

## UI Hints

Use `hint(...)` to attach UI presentation metadata at the definition level:

```rust
#[modular_agent(
    title = "My Module",
    category = "LLM",
    hint(color = 3, width = 2, height = 1),
)]
```

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| color | integer (1-7) | unset | Node color index |
| width | integer (>0) | 1 | Block width (pixels when `free_size` is set) |
| height | integer (>0) | 1 | Block height (pixels when `free_size` is set) |
| free_size | boolean | unset | Not tied to the grid: `width`/`height` are read as pixels, and neither resizing nor dragging snaps to the grid |
| no_resize | boolean | unset | Node cannot be resized (no resize handles) |
| background | boolean | unset | Render the node behind other nodes |
| bg_color | integer (1-7) or "#rrggbb" | unset | Node background color. Opaque by default; translucency comes from a UI-package `nodeStyles` entry |
| fg_color | integer (1-7) or "#rrggbb" | unset | Node foreground (text) color for the node body |

Definition-level `hints` apply to all instances of the module type.
Instance-level overrides use `ModuleSpec.extensions`.

## Configuration Types

| Type | Macro | Example |
|------|-------|---------|
| String | `string_config` | `string_config(name = "url", default = "")` |
| Integer | `integer_config` | `integer_config(name = "limit", default = 100)` |
| Number | `number_config` | `number_config(name = "threshold", default = 0.5)` |
| Boolean | `boolean_config` | `boolean_config(name = "enabled", default = true)` |
| Text (multiline) | `text_config` | `text_config(name = "script")` |
| Object (JSON) | `object_config` | `object_config(name = "options", hidden = true)` |
| Array | `array_config` | `array_config(name = "items")` |

## Lifecycle Methods

```rust
#[async_trait]
impl AsModule for MyModule {
    // Required: Constructor
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self, Error>;

    // Optional: Called when module starts
    async fn start(&mut self) -> Result<(), Error> { Ok(()) }

    // Optional: Called once the modules started along with this one can all
    // take input. Emit startup values here: from start() they are lost when
    // the target starts later.
    async fn patch_started(&mut self) -> Result<(), Error> { Ok(()) }

    // Optional: Called when module stops
    async fn stop(&mut self) -> Result<(), Error> { Ok(()) }

    // Optional: Called when config changes at runtime
    fn configs_changed(&mut self) -> Result<(), Error> { Ok(()) }

    // Main processing logic
    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value)
        -> Result<(), Error>;
}
```

## Saved Values

A field of type `Saved<T>` (`T`: serde, `Clone`) holds a value that core saves and gives
back to the module when it is made again: after the patch is stopped and started, in the
copy made again for a persistent instance, and in a workspace after the application
restarts. The macro finds the field by its type; there is nothing to register.

```rust
#[modular_agent(title = "Counter", category = CATEGORY, inputs = [PORT_IN], outputs = [PORT_COUNT])]
struct CounterModule {
    data: ModuleData,
    count: Saved<i64>,
}

// new(): the value the field has when nothing is saved for it
count: Saved::new(0),

// process()
let n = self.count.get() + 1;
self.count.set(n);
```

- The saved value is in the field before `start()` runs, so the module needs no code for
  the restored case. Do not reset the field in `start()` or `stop()`.
- `set()` replaces the value whole, and it is written when the call into the module
  returns (`start`, `process`, `patch_started`, `stop`, `configs_changed`). Keep it small;
  a value set from a spawned task is not written until one of those calls returns.
- Where the value is kept is core's business (patch name, node id, instance, field name):
  never build a key or a file name for it. A renamed field starts from its initial value,
  since the field name is part of where the value is kept. Changing `T` so that the old
  value no longer deserializes makes the module fail to start until the value is cleared
  (`ModularAgent::clear_saved`, MCP tool `clear_saved`).
- Modules of a patch without a name and copies of a scoped instance are not saved; there
  the field behaves like an ordinary one.
- A value that grows — a history, a log — is a `SavedJournal<T>` (`T`: serde), saved the
  same way but one entry at a time: `append(entry)`, `entries()` for the ones the module
  still reads, `release(|entry| ...)` for the ones it is done with (they leave the field
  and memory; a workspace keeps them in the file and a start reads them back), and
  `rotate()` to start over, leaving what was written as it is. Nothing in a journal is
  changed or removed: record a correction as another entry.
- Not for `Value`, contexts, or resources (clients, sockets, task handles).

## Output, Back-pressure and Aborted Flows

- `self.output(ctx, port, value).await` puts the value into the queue of each connection
  leaving the port. When a queue is full the call waits for the consumer (unless the
  connection is set to drop), so a module is paced by what it feeds. Do not work around
  it by buffering.
- A module's own tasks (timers, listeners, subscriptions) emit with
  `ma.send_module_out(id, ctx, port, value).await` and wait the same way. From a plain
  thread, `runtime.block_on(...)` it. `try_output` / `try_send_module_out` skip a full
  connection instead of waiting and are for synchronous code only (`configs_changed`).
- An input port that only ever needs the newest value can say so, and connections into it
  follow unless they set their own:
  `input_policy(port = PORT_INPUT, policy = drop_old, capacity = 1)`.
- Once a flow is aborted its values are discarded before `process()` sees them. Select on
  `ctx.cancel_token()` at long awaits to stop early. What a module emits to *close* an
  aborted flow (a final message, the result of a pending tool call) must go out with
  `ctx.with_wind_down()`, or it is discarded at the next module.
- Managed streams carry typed items and terminal notifications, separate from
  ordinary values. Ports have no Value/Stream mode metadata.
- For item-wise transformations and filters, implement only `process`. The default
  `process_stream` calls it for each item; ordinary `output` sends into the matching
  output stream. Core forwards the end to every output, including empty branches.
  Output ports are fixed at the first notification, and outputs must finish before
  `process` returns. Preserve the supplied context when emitting values.
- Override `process_stream` for aggregation, input joins, deferred output, timers,
  or execution boundaries. Keep stream state in `ExecutionLocal`, distinguish input
  stream IDs and ports, and register background work with its execution. If this
  contract has not been implemented, reject stream input before any side effect.
- Plain values, including arrays, are not implicitly wrapped in a finite stream.
  Collect requires an explicit end and emits one array item followed by an end.
  Legacy Collect / Legacy Collect Ok retain the old Map-frame behavior.
- `try_output` remains unsupported inside a managed execution; use awaited `output`.
  `StreamEvent` encoded as a Value is a legacy data representation, not a managed end.

## Accessing Configs

```rust
let config = self.configs()?;
let url = config.get_string_or_default("url");    // Returns empty string if not set
let limit = config.get_integer_or("limit", 100);  // Use get_*_or for custom default
let enabled = config.get_bool_or("enabled", true);
// Note: get_*_or_default() uses built-in defaults, get_*_or(key, default) for custom
```

## Error Handling

Use `Error` variants:

```rust
Error::InvalidValue("Invalid input format".into())
Error::InvalidConfig("Missing required config".into())
Error::IoError(format!("Network error: {}", e))
```

## Connection Caching Pattern (DB Modules)

A connection, client or device is not kept in a `static`. Ask core for it by the
settings it is made from; modules that pass equal keys share one, and it is released
when the last of them lets go:

```rust
async fn get_client(ma: &ModularAgent, url: &str) -> Result<Resource<Client>> {
    ma.resource(url.to_string(), || create_client(url)).await
}

// in process():
let client = get_client(self.ma(), &url).await?;
client.query(...).await?;   // Resource<Client> derefs to Client
```

Hold the `Resource` for as long as the module uses it — for one call, or in a field
from `start()` to `stop()` for a connection that has to stay open. `resource_with` takes
`ResourceOptions`: `idle(duration)` keeps the resource for a user that comes back, and
`close(|r| async { ... })` closes it with an async function. Call `retire()` on a
resource that has ended by itself, so the next caller makes a new one. See "Resources"
in `crates/modular-agent-core/CLAUDE.md`.
