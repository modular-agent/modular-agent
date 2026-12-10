<div align="center">

<img alt="Modular Agent" width="150" height="150" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/crates/modular-agent-core/doc/images/Square150x150Logo.png">
<br/>

<img alt="modular-agent-core" height="40" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/crates/modular-agent-core/doc/images/modular_agent_core_title.svg">
<br/>
<br/>

![Language](https://img.shields.io/github/languages/top/modular-agent/modular-agent)
[![Crates.io](https://img.shields.io/crates/v/modular-agent-core.svg)](https://crates.io/crates/modular-agent-core)
[![Documentation](https://docs.rs/modular-agent-core/badge.svg)](https://docs.rs/modular-agent-core)
[![License](https://img.shields.io/crates/l/modular-agent-core.svg)](https://github.com/modular-agent/modular-agent#license)

[English](https://github.com/modular-agent/modular-agent/blob/main/crates/modular-agent-core/README.md) | [日本語](https://github.com/modular-agent/modular-agent/blob/main/crates/modular-agent-core/README_ja.md)

</div>

A Rust framework that composes modules into an agent with stream-based message orchestration.

## Overview

modular-agent-core is the orchestration engine of the [Modular Agent](https://github.com/modular-agent/modular-agent) project: modules are wired into **patches** — JSON-defined graphs of connected modules — and values stream through them asynchronously. This crate provides the runtime (module lifecycle, message routing, patch loading) and the `#[modular_agent]` macro for defining modules; it deliberately has minimal dependencies so it can be embedded into CLI tools, desktop apps, or servers.

Module implementations live in separate crates: [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) (utilities) and [modular-agent-llm](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-llm) (LLM integrations) in the same repository, plus a growing set of [module libraries](https://github.com/modular-agent/modular-agent#module-libraries) in their own repositories. The [Modular Agent desktop app](https://github.com/modular-agent/modular-agent/tree/main/apps/desktop) is a visual editor built on this crate.

## Installation

```toml
[dependencies]
modular-agent-core = "0.36"
```

To disable default features:

```toml
[dependencies]
modular-agent-core = { version = "0.36", default-features = false, features = ["llm"] }
```

## Quick Start

```rust
use std::time::Duration;

use modular_agent_core::{
    ChannelKey, Error, ModularAgent, ModularAgentEvent, ModuleContext, Value,
};

#[tokio::main]
async fn main() -> Result<(), Error> {
    // 1. Initialize
    let ma = ModularAgent::init()?;
    ma.ready().await?;

    // 2. Subscribe to output BEFORE starting (avoid race condition)
    let output = ChannelKey::global("output");
    let mut rx = ma.subscribe_to_event(move |envelope| {
        if let ModularAgentEvent::ChannelUpdated { channel, value } = envelope.event {
            if channel == output { return Some(value); }
        }
        None
    });

    // 3. Load and start patch
    let patch_id = ma.open_patch_from_file("patch.json", None).await?;
    ma.start_patch(&patch_id).await?;

    // 4. Send input / receive output
    ma.write_channel(&ChannelKey::global("input"), ModuleContext::new(), Value::string("hello"))
        .await;
    if let Some(value) = rx.recv().await {
        println!("Output: {:?}", value);
    }

    // 5. Cleanup
    ma.shutdown(Duration::from_secs(5)).await?;
    Ok(())
}
```

## Concepts

### ModularAgent

`ModularAgent` is the orchestrator. `init()` collects every module definition registered in the binary; `ready().await` starts the runtime. Patches are loaded with `open_patch_from_file` (or built programmatically) and controlled with `start_patch` / `stop_patch`. `write_channel` writes a value to a channel, `subscribe_to_event` observes everything the engine emits (channel updates, module errors, structure changes), and `shutdown(timeout)` shuts the runtime down: it stops running patches, waits for their tasks, drains MCP connections, and errors with `Error::ShutdownTimeout` if the timeout elapses. `quit()` remains for tests and simple cases.

### Definitions and Specs

An **`ModuleDefinition`** is the blueprint the `#[modular_agent]` macro generates and registers: kind, title, description, category, UI hints, port lists, and config specs (each config key with its type and default). An **`ModuleSpec`** is one instance of a definition inside a patch: an id, the `def_name` referencing the definition, the instance's ports and config values, and editor metadata such as position.

A module has two ids. In a patch file, `id` is the **node id**: it stays the same across saves and loads, and connections refer to it. A module added to a loaded patch gets a random 16-digit hex node id; ids written by hand are kept as they are. In a loaded patch, `id` is the **runtime id**, unique in the process and assigned anew on every load, and the node id is carried in `node_id`. `PatchSpec::to_json` writes the file form.

A patch can have frames, and a frame can run as several instances, each a copy of the modules in it; the modules in no frame exist once and serve every instance. A value that enters a frame on a connection from outside it goes to the instance named by what the value has at the frame's `key` path, which is made when the first such value arrives; a flow that already runs in an instance of the frame stays in it; and a frame without a `key` passes the value to the modules as the patch has them. A value that lacks the key a frame asks for is not delivered on that connection, and the module that sent it gets an error. Connections that leave a frame deliver as anywhere else. A definition with `shared` cannot be put into a frame. A Custom Tool stands outside the frames: when the modules connected between its `tool_in` and `tool_out` are in a frame, they run, by default, in an instance made for each call.

When a patch written against older definitions is opened, `reconcile_spec()` migrates each spec: missing config keys are filled with the current defaults, keys that no longer exist in the definition are renamed with a `_` prefix (a module can still read them once in `new()` for lazy migration before they are stripped), and ports and config specs are overwritten from the current definition.

### Patch JSON

A patch is a JSON file with `modules` and `connections`. This is [`examples/patches/echo.json`](https://github.com/modular-agent/modular-agent/blob/main/crates/modular-agent-core/examples/patches/echo.json), which routes an external input straight to an external output:

```jsonc
{
  "id": "echo",
  "name": "Echo",
  "modules": [
    {
      "id": "in", // node id: stable across loads, referenced by connections
      "def_name": "modular_agent_core::channel_module::ExternalChannelInModule",
      "outputs": ["value"], // this module's output ports
      "configs": { "name": "input" } // config values for this instance
    },
    {
      "id": "out",
      "def_name": "modular_agent_core::channel_module::ExternalChannelOutModule",
      "inputs": ["value"], // this module's input ports
      "configs": { "name": "output" }
    }
  ],
  "connections": [
    {
      "source": "in", // source module id
      "source_handle": "value", // output port on the source
      "target": "out", // target module id
      "target_handle": "value" // input port on the target
    }
  ]
}
```

### Ports and `config:` Handles

Connections normally target an input port, but a `target_handle` of the form `config:<key>` streams values into the target's **config** instead — so a config value can be computed by the graph at runtime rather than set statically. For example, feeding a separator into a String Join module:

```json
{
  "source": "sep_input",
  "source_handle": "value",
  "target": "join",
  "target_handle": "config:sep"
}
```

### Value

`Value` is the value type that flows through connections. Cloning is cheap — large payloads are behind `Arc`, and collections are immutable (`im`) structures.

| Variant | Content |
| --- | --- |
| `Unit` | Empty value, used as a trigger signal |
| `Boolean` | `bool` |
| `Integer` | `i64` |
| `Number` | `f64` |
| `String` | UTF-8 string |
| `Image` | Image data (`image` feature) |
| `Array` | Ordered array of values |
| `Object` | String-keyed map of values |
| `Tensor` | `f32` tensor, for embeddings etc. |
| `Message` | LLM chat message (`llm` feature) |
| `Error` | An `Error` carried as a value |

### ModuleContext

Every external trigger creates a `ModuleContext` that travels with the values it produces, identifying one flow across modules end to end. It carries patch-scoped variables, a frame stack that tracks branching lineage through nested map operations (index and length per frame), and an optional `CancellationToken` for cancelling long-running work.

### Explicit Executions and Typed Streams

This section and the composition APIs below require the **`structured-execution`**
Cargo feature, which is disabled by default. Enable it on `modular-agent-core` for
Rust APIs, or on `modular-agent-std` for the execution and event nodes as well:

```toml
modular-agent-std = { version = "0.36", features = ["structured-execution"] }
```

Without the feature, execution APIs, stream delivery state, and the new nodes are
not compiled. Legacy Value delivery, `StreamEvent`, and `FlowLocal` remain available.
`test-utils` does not enable the feature. Cargo features are additive: another
dependency can enable core's feature even when the standard library's is off.
That combination is supported; stateful legacy nodes reject streams when their
dedicated stream implementation is unavailable.

The Rust API can opt into finite, structured execution without changing existing
patch JSON or legacy modules. `ModularAgent::start_execution(patch, context, body)`
starts a body with an `ExecutionScope` and returns an `ExecutionHandle`. Each call
gets a new `ExecutionId`, even when it reuses a context. The scope belongs to a
running patch and optionally an existing instance named by the context.

- `scope.spawn_child(body)` starts a child execution. Await its handle to decide
  how to handle success, failure or cancellation; child failure does not silently
  fail the parent. Parent cancellation cancels all descendants; cancelling a child
  leaves its siblings alone.
- `scope.spawn_task(future)` registers helpers and timers. Helper errors and panics
  fail the owner. On cancellation, futures are dropped and joined. Use RAII for
  cleanup. Detached tasks and blocking code that never yields are not managed.
- Returning from the body requests completion. `handle.wait()` publishes the one
  final `ExecutionOutcome` after registered work drains and local state is dropped.
  A queue becoming empty does not complete a running body. Dropping a handle does
  not cancel work; call `cancel()` explicitly.
- `ExecutionLocal<T>::new(module_id, name)` provides typed, execution-owned state
  with `insert`, `with`, and `take`. Namespaces isolate modules. Values are released
  at execution end even if a context or scope is retained. `with` callbacks must
  not re-enter execution APIs. The initial API has no TTL or silent eviction.

For a graph boundary, register `scope.subscribe_output(module, port, policy,
capacity)` before feeding `scope.input_stream(module, port, policy, capacity)`.
Module arguments are exact runtime ids, including copied ids for an instance.
The default `AsModule::process_stream(ctx, port, StreamInput)` calls `process`
for each item and forwards endings, including empty branches. It supports
synchronous transforms and filters whose outputs finish before `process` returns.
Stateful or deferred handlers override `allows_stream_adapter()` to return false
(this hook is always available) and provide their own feature-gated `process_stream`.
Direct implementations of `Module` reject streams by default. A module opens its output with
`ma.open_output_stream(ctx, module_id, port).await`, sends values with `send`, and
closes it with `finish(StreamOutcome)`. Track separate output handles per incoming
`StreamId` when inputs can interleave. Forwarding or merging endings is explicit.
See [the execution integration tests](tests/execution_test.rs) for a full pipeline.

Close streams opened by the execution body before returning; module-owned streams
may finish while callbacks drain. An empty stream still has an end. Ending one
stream does not end its execution: the body can call a tool or open another stream.
Unfinished streams fail instead of being silently abandoned. Data queues retain
their `wait`, `drop_new`, and `drop_old` policies; terminal notifications do not use
data capacity and follow all retained earlier values. Output destinations are
frozen when a stream opens. Losing a destination fails its execution.

Cancellation is out of band: queued data is purged, blocked sends and receives are
released, and running callbacks are dropped. `StreamHandle::wait()` observes the
producer's terminal outcome even when callbacks cannot run. A producer's terminal
success does not guarantee downstream success; await the execution for that.
Patch stop, instance release, and shutdown cancel and join their executions.

Legacy `StreamEvent` values, `FlowLocal`, and ordinary `process` remain unchanged.
Typed execution contexts cannot be sent through legacy value output or channels;
config ports are also unsupported. The standard library provides Run (four
execution policies), For Each, Subflow Return, Collect, and event operators when
its feature is enabled. Run/For Each currently require one wired body path ending
at Subflow Return; branching, cycles, and nested Run/For Each are unsupported.
See the [walkthrough and migration limits](../../examples/execution/README.md).
General boundary serialization and migration of remaining modules are follow-ups.

### Finite Calls and Composition

`scope.spawn_call(max_values, body)` starts a child whose body returns `Vec<Value>`.
`CallHandle::wait()` returns a `CallResult` only after the child, its registered
helpers and descendants have finished and its local state has been released.
`CallResult::into_values()` returns values only on success. Values retained on a
failed call are partial observations, accessible separately from its outcome.
Unlike `ExecutionHandle`, dropping an unfinished **CallHandle cancels its call**;
the parent still waits for cleanup. A closure owns its allocations while running;
`max_values` validates its returned vector, not arbitrary allocations inside it.

`scope.call_subflow(SubflowCall, inputs)` invokes an existing typed graph using exact
runtime ports. It subscribes to all declared outputs before feeding the input, and
drains outputs concurrently with input delivery, including under back-pressure.
Each declared output must emit **exactly one finite stream**, even when it emits no
values. Output values are returned in declared port order, then stream order.
Missing, duplicate or unfinished streams fail the call; failed/cancelled output
ends cancel remaining call work. A successful output end alone does not complete
the call. Subscriptions remain until the execution finishes so extra streams and
late helper failures cannot be mistaken for success. Collection happens outside
the child body, so a missing output can be detected when the child finishes.

`StreamCollector` collects one stream with a value-count limit; `push` takes typed
notifications and `finish` requires a successful terminal notification. Errors
are sticky, with no silent eviction. `StreamReceiver::collect(max_values)` is the
async convenience form. It observes stream completion; use `call_subflow` or await
the execution separately when whole-execution success matters.

`scope.for_each(inputs, GroupOptions, body)` is a complete array operation: each
item gets a fresh child execution and may return zero or more values. There is no
mandatory separate Collect node. `scope.join_calls(named_branches, options)` uses
the same engine with a declared set of unique branch names and a new composition
execution, so nested and repeated joins cannot mix results.

- Default concurrency is 1; set a positive `concurrency` for bounded parallelism.
- `ResultOrder::Input` preserves input / declared-branch order; `Completion` orders
  results by observed completion. Each branch also retains its input index/name.
- `FailurePolicy::FailFast` stops admission, cancels active siblings and joins them
  before returning failure. Branches not started have no execution id and are
  marked cancelled. With `AllSettled`, individual failures are recorded in
  `GroupResult::branches` and the group succeeds once all branches settle.
- `GroupResult::into_values()` flattens successful branches. Inspect `branches`
  when using AllSettled to distinguish failure, cancellation and empty success.
- Empty input, an empty join and all-filtered output succeed with `[]`.
- `max_branches` bounds bookkeeping; `max_values` bounds each call and the total
  retained group results, including partial observations and reorder buffers.
  Exceeding a limit fails explicitly even in AllSettled mode. Active calls can
  each hold up to their own limit; capacities count values, not bytes.

```rust
// Inside an execution body:
use modular_agent_core::{GroupOptions, Value};
let result = scope.for_each(
    vec![Value::integer(1), Value::integer(2)],
    GroupOptions { concurrency: 2, ..Default::default() },
    |_child, value| async move { Ok(vec![Value::integer(value.as_i64().unwrap() * 2)]) },
).await?;
let values = result.into_values()?; // [2, 4], regardless of completion order
```

### Admission, Recovery and Deadlines

`scope.execution_queue(ExecutionQueueOptions)` creates an owned child scheduling
boundary. `submit` returns a request receipt; dropping a receipt does not cancel
an accepted request. Call `close` after the last input and `wait` to drain accepted
requests. Dropping the queue cancels it. Its parent waits for its children and
pending receipts to be released; a queue intentionally left open keeps work alive.

| Execution policy | Behavior |
| --- | --- |
| `Sequential` (default) | Start the next call after the previous call's cleanup |
| `Parallel { concurrency }` | At most the explicitly configured number of active calls |
| `Latest` | Invalidate and cancel the previous call, wait for cleanup, then start the newest pending request |
| `IgnoreWhileRunning` | Return `Ignored` while a request is pending or running |

Waiting inputs have a positive `capacity`, separate from active slots. Admission
is `Wait`, `Reject` or `DropOldest`; rejected requests return `Rejected`, replaced
ones return `Superseded`. Latest always retains just the newest pending request.
Cancellation resolves pending receipts as `Cancelled` and wakes blocked submitters.
An individual failed call is returned as `Completed(CallResult { outcome: Failed,
.. })`; it does not automatically fail the queue or the parent.

Latest serializes admission with result publication. Once a new request is
accepted, an older generation cannot publish a normal result. Only calls owned
by that queue are cancelled. Results already published and external side effects
cannot be retracted. These APIs publish finite results, not live value streams
across the policy boundary.

`call.timeout(duration).await` measures from call creation through complete child
cleanup. A result already ready at the deadline wins; otherwise the call is
cancelled and joined before returning `Error::Timeout`. Parent cancellation stays
`Cancelled`. The deadline triggers cancellation, so cleanup can extend the time
until return. `scope.recover(call, max_values, fallback)` invokes a fresh fallback
child only for failure and only after cleanup. Use `recover_result` with a timeout
result. Cancellation is not recovered; fallback failure is returned without an
implicit retry. Timers use Tokio time and are tested with a paused clock.

See [composition integration tests](tests/composition_test.rs) for real graph calls,
bounded queues, nested joins, recovery and cancellation examples.

### Built-in Channel Modules

Four built-in modules bridge the module network with the outside world:

| Module | Title | Role |
| --- | --- | --- |
| `ExternalChannelInModule` | `ExtIn->` | Entry point: outputs what is written to the process-wide channel `name`, by `write_channel()` or an `->ExtOut` of the same name |
| `ExternalChannelOutModule` | `->ExtOut` | Exit point: writes what it receives to the process-wide channel `name`, which emits `ModularAgentEvent::ChannelUpdated` |
| `LocalChannelInModule` | `LocalIn->` | Like `ExtIn->`, on a channel shared only within its patch |
| `LocalChannelOutModule` | `->LocalOut` | Like `->ExtOut`, on a channel shared only within its patch |

### Registration

The `#[modular_agent]` macro registers each definition with the [inventory](https://crates.io/crates/inventory) crate at link time; `ModularAgent::init()` collects them all, so linking a module crate (a `use` is enough) is all it takes to make its modules available. One constraint follows: **exactly one copy of modular-agent-core may exist in the dependency graph**. Two copies mean two separate inventory registries, and modules registered in one are invisible to the other — module crates must depend on the same core (in the Modular Agent workspace, by path).

## Writing an Module

Define a struct with the `#[modular_agent]` macro and implement `AsModule`:

```rust
use modular_agent_core::{
    ModuleContext, ModuleData, Error, ModuleSpec, Value, AsModule, ModularAgent,
    async_trait, modular_agent,
};

/// Repeats the input string.
///
/// # Ports
/// - Input `input`: String to repeat
/// - Output `output`: The repeated string
///
/// # Configuration
/// - `count`: Number of repetitions
#[modular_agent(
    title = "Repeat",
    category = "Example",
    inputs = ["input"],
    outputs = ["output"],
    integer_config(name = "count", default = 2),
)]
struct RepeatModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for RepeatModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self, Error> {
        Ok(Self { data: ModuleData::new(ma, id, spec) })
    }

    async fn process(
        &mut self,
        ctx: ModuleContext,
        _port: String,
        value: Value,
    ) -> Result<(), Error> {
        let count = self.configs()?.get_integer_or("count", 2);
        let out = value.as_str().unwrap_or_default().repeat(count as usize);
        self.output(ctx, "output".into(), Value::string(out)).await
    }
}
```

- The `///` doc comment becomes the definition's `description`, rendered as markdown in the desktop app — write it for the person wiring up the workflow.
- Config macros: `string_config`, `integer_config`, `number_config`, `boolean_config`, `text_config`, `object_config`, `array_config`.
- Optional lifecycle methods: `start()`, `stop()`, `patch_started()` — called once the modules started along with this one can all take input, the place to emit startup values — and `configs_changed()` for reacting to runtime config edits.

Reference implementations: [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) and [modular-agent-llm](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-llm) in-tree, or [SlackPostModule](https://github.com/modular-agent/modular-agent-slack/blob/main/src/modules.rs) for a standalone module crate.

## Running a Patch

The bundled CLI example runs a patch with stdin/stdout wired to the named external channels (requires the default `file` feature):

```bash
cargo run --example cli -- examples/patches/echo.json -i input -o output
```

For real use, the [`ma` CLI](https://github.com/modular-agent/modular-agent/tree/main/apps/cli) is a full patch runner built on this crate:

```bash
echo "Hello" | ma run ./patch.json
ma serve --workspace ./my-workspace --listen 127.0.0.1:8080
```

## Workspaces

With the `workspace` feature, a host runs patches from a workspace: any directory with a `.modular_agent/` holding `settings.json` (global configs, the built-in MCP server's settings, and the patches to start automatically) and `patches/`. Settings are layered: the user's `~/.modular_agent/settings.json` is the base for every workspace, the workspace's own `settings.json` overrides it key by key, and settings a host takes from its command line override both. The desktop app and `ma serve` both use it, so a workspace built in the editor runs unchanged as a server.

```rust
use modular_agent_core::user_config_dir;
use modular_agent_core::workspace::{OpenOptions, Workspace};

let ws = Workspace::open(
    "./my-workspace",
    OpenOptions {
        // The user's config directory: `$MA_CONFIG_DIR`, else `~/.modular_agent`.
        // `None` opens the workspace without user settings.
        config_dir: user_config_dir(),
        // Settings from the command line (`Settings::from_arg`), if any.
        overrides: None,
    },
)?;
// `${VAR}` in global config values expands from the environment here; entries
// that cannot be applied (unknown module or key, unset variable) come back as
// warnings for the host to judge.
for warning in ws.apply_global_configs(&ma) {
    eprintln!("{warning}");
}
// Failures are returned per patch; the rest still start.
for (name, err) in ws.auto_start(&ma).await {
    eprintln!("{name}: {err}");
}
```

## Feature Flags

| Feature           | Default | Description                                              |
| ----------------- | ------- | -------------------------------------------------------- |
| `file`            | Yes     | File handling support for patches                        |
| `image`           | Yes     | Image processing via photon-rs                           |
| `llm`             | Yes     | LLM integration with Message and ToolCall types          |
| `mcp`             | Yes     | Model Context Protocol integration                       |
| `mcp-http-client` | No      | Streamable HTTP client transport for remote MCP servers  |
| `http`            | No      | Routes that linked crates serve on the host's HTTP server |
| `mcp-server`      | No      | Built-in MCP server (implies `file` and `http`)          |
| `workspace`       | No      | Workspace directory: layered settings.json and patches/ in `.modular_agent/` (implies `file`) |
| `test-utils`      | No      | Testing utilities                                        |

## External Agent Editing (MCP Server)

With the `mcp-server` feature, a host application can expose its running `ModularAgent` over an MCP endpoint, so external AI agents such as Claude Code can inspect module definitions, build and edit patches, and verify running flows through natural language.

```toml
modular-agent-core = { version = "0.36", features = ["mcp-server"] }
```

```rust
use modular_agent_core::mcp_server::{McpServerConfig, mcp_router};

// A Router serving streamable HTTP at /mcp; the host owns the listener.
let (router, handle) = mcp_router(
    ma.clone(),
    McpServerConfig {
        // Root directory for the save_patch tool; None disables saving.
        patches_dir: Some("/path/to/patches".into()),
        // Required Bearer token; None disables authentication.
        token: Some("secret".into()),
        // Host headers accepted besides loopback, when listening beyond it.
        allowed_hosts: vec![],
    },
);
let listener = tokio::net::TcpListener::bind("127.0.0.1:8765").await?;
let shutdown = CancellationToken::new();
let server = tokio::spawn(
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .into_future(),
);
// ... stop the MCP sessions first, then the HTTP server:
handle.stop().await;
shutdown.cancel();
server.await??;
```

Connect from Claude Code:

```bash
claude mcp add --transport http modular-agent http://127.0.0.1:8765/mcp \
    --header "Authorization: Bearer secret"
```

Then ask, for example:

> Create a flow that listens to a Slack channel, sends each message to a Chat module, and posts the reply back to the channel.

The server exposes 23 tools:

- **Definitions** — `list_module_definitions`, `get_module_definition`
- **Patch CRUD** — `list_patches`, `create_patch`, `get_patch_spec`, `save_patch`
- **Module / connection editing** — `add_module`, `update_module_spec`, `set_module_configs`, `remove_module`, `add_connection`, `remove_connection`
- **Frames** — `add_frame`, `update_frame`, `remove_frame`, `set_module_frame`
- **Instances and saved values** — `get_patch_instances`, `clear_saved`
- **Run & verify** — `start_patch`, `stop_patch`, `write_channel`, `get_module_errors`, `get_external_outputs`

`add_connection` optionally takes a `policy` (`wait`, `drop_new` or `drop_old`: what happens to a value that arrives while the connection's queue is full) and a `capacity` (how many values the queue holds). "Latest only" is `drop_old` with a capacity of 1. To change them on an existing connection, remove it and add it again.

A frame says which modules are copied for each instance: the ones put in it, with `add_module`'s `frame` or with `set_module_frame`. Its `key` is the path at which a value entering the frame names its instance.

A typical session: `list_module_definitions` to discover the catalog, then `create_patch` → `add_module` ×4 (Slack Listener, Slack To Message, Chat, Slack Post) → `add_connection` ×3 → `save_patch`. The flow can then be verified end to end: `start_patch`, feed a test value with `write_channel`, and poll `get_external_outputs` / `get_module_errors`. Both polling tools return `latest_seq` — the seq of the last record returned — which the client passes back as `since_seq` on the next call to receive only new records; `dropped > 0` means the event collector fell behind the broadcast stream and some events were never captured. Separately, the capture buffer keeps only the most recent 200 records per kind, so records not polled in time can age out without affecting `dropped`. Structure changes emit `ModularAgentEvent::PatchStructureChanged` so hosts (e.g. modular-agent-desktop) can refresh their UI live.

`mcp_router` only builds the router; the host owns the listener and decides where it binds. When `token` is set, every request must carry an `Authorization: Bearer <token>` header and is rejected with 401 otherwise; without a token the server is unauthenticated, so keep it on loopback. Requests whose `Host` is neither loopback nor in `allowed_hosts` are rejected (DNS rebinding protection). `modular-agent-desktop` serves it on `127.0.0.1` via Settings → Core (with an auto-generated token); `ma` via `--listen`, taking the token from `MA_TOKEN`, which it requires beyond loopback.

## Documentation

- API documentation: [docs.rs/modular-agent-core](https://docs.rs/modular-agent-core)
- Project documentation: [modular-agent.github.io/docs](https://modular-agent.github.io/docs/)

## Related Repositories

### Applications

- [modular-agent-desktop](https://github.com/modular-agent/modular-agent/tree/main/apps/desktop) - Visual patch editor (Tauri 2 + Svelte 5)
- [modular-agent-cli](https://github.com/modular-agent/modular-agent/tree/main/apps/cli) - `ma` command-line patch runner

### In-tree Module Libraries

- [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) - Standard utility modules (50+)
- [modular-agent-llm](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-llm) - LLM integrations (OpenAI, Claude)

Many more module libraries — web, messaging, media, databases — live in their own repositories; see the [full list](https://github.com/modular-agent/modular-agent#module-libraries).

### Plugins

- [tauri-plugin-modular-agent](https://github.com/modular-agent/modular-agent/tree/main/crates/tauri-plugin-modular-agent) - Tauri plugin bridge

## License

Licensed under the [Apache License, Version 2.0](https://github.com/modular-agent/modular-agent/blob/main/LICENSE_APACHE-2.0).
