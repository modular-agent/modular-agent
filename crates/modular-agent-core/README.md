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

Module implementations live in separate crates: [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) (utilities) in the same repository, plus a growing set of [module libraries](https://github.com/modular-agent/modular-agent#module-libraries) in their own repositories. The [Modular Agent desktop app](https://github.com/modular-agent/modular-agent/tree/main/apps/desktop) is a visual editor built on this crate.

## Installation

```toml
[dependencies]
modular-agent-core = "0.35"
```

To disable default features:

```toml
[dependencies]
modular-agent-core = { version = "0.35", default-features = false }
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

`Value` is the value type that flows through connections. Clones share large payloads through `Arc` and use persistent collections for arrays and objects. Use Core's `value_array!` and `value_object!` macros to construct a `ValueArray` or `ValueObject`.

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
| `Error` | An `Error` carried as a value |

### ModuleContext

A `ModuleContext` travels with each value. It identifies the flow started by an external input, carries variables and an optional `CancellationToken`, and can mark a final value for delivery after cancellation.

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

Reference implementations: [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) in-tree, or [SlackPostModule](https://github.com/modular-agent/modular-agent-slack/blob/main/src/modules.rs) for a standalone module crate.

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
| `mcp-server`      | No      | Built-in MCP server (implies `file`)                     |
| `workspace`       | No      | Workspace directory: layered settings.json and patches/ in `.modular_agent/` (implies `file`) |
| `test-utils`      | No      | Testing utilities                                        |

## External Agent Editing (MCP Server)

With the `mcp-server` feature, a host application can expose its running `ModularAgent` over an MCP endpoint, so external AI agents such as Claude Code can inspect module definitions, build and edit patches, and verify running flows through natural language.

```toml
modular-agent-core = { version = "0.35", features = ["mcp-server"] }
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

> Create a patch that forwards values from the external channel input to the external channel output.

The server exposes 17 individual tools and `run_script`.

- **Definitions** — `list_module_definitions`, `get_module_definition`
- **Patch CRUD** — `list_patches`, `create_patch`, `get_patch_spec`, `save_patch`
- **Module / connection editing** — `add_module`, `update_module_spec`, `set_module_configs`, `remove_module`, `add_connection`, `remove_connection`
- **Run & verify** — `start_patch`, `stop_patch`, `write_channel`, `get_module_errors`, `get_external_outputs`

A typical session: `list_module_definitions` to discover the catalog, then `create_patch` → `add_module` ×2 (ExternalChannelIn, ExternalChannelOut) → `add_connection` → `save_patch`. The flow can then be verified end to end: `start_patch`, feed a test value with `write_channel`, and poll `get_external_outputs` / `get_module_errors`. Both polling tools return `latest_seq` — the seq of the last record returned — which the client passes back as `since_seq` on the next call to receive only new records; `dropped > 0` means the event collector fell behind the broadcast stream and some events were never captured. Separately, the capture buffer keeps only the most recent 200 records per kind, so records not polled in time can age out without affecting `dropped`. Structure changes emit `ModularAgentEvent::PatchStructureChanged` so hosts (e.g. modular-agent-desktop) can refresh their UI live.

`mcp_router` only builds the router; the host owns the listener and decides where it binds. When `token` is set, every request must carry an `Authorization: Bearer <token>` header and is rejected with 401 otherwise; without a token the server is unauthenticated, so keep it on loopback. Requests whose `Host` is neither loopback nor in `allowed_hosts` are rejected (DNS rebinding protection). `modular-agent-desktop` serves it on `127.0.0.1` via Settings → Core (with an auto-generated token); `ma` via `--listen`, taking the token from `MA_TOKEN`, which it requires beyond loopback.

### JavaScript Control

Use `run_script` to combine tool calls in a single MCP request. The CLI and Desktop register
JavaScript on startup. Other hosts must register a `javascript` interpreter supporting
`InterpreterPurpose::Control` on the agent. The individual tools work without an interpreter.

Pass the following object as the tool arguments to create a named patch and inspect it.

```json
{
  "source": "{ const patch = await ma.create_patch(x.name); return await patch.get_spec(); }",
  "input": {"name": "Demo"},
  "timeout_ms": 30000
}
```

Write a JavaScript expression or a block with an explicit return. The built-in `ma` object
needs no import. Use `x` for the input (default null). Await each operation.

| Object | Methods |
| --- | --- |
| `ma` | `create_patch(name)`, `list_patches()`, `get_patch(id)`, `list_module_definitions()`, `get_module_definition(name)` |
| Patch | `get_spec()`, `get_modules()`, `add_module(name, configs?, layout?)`, `connect(source, output, target, input)`, `disconnect(source, output, target, input)`, `start()`, `stop()`, `save(name?)`, `get_errors(options?)` |
| Module | `update(changes)`, `set_configs(configs)`, `remove()` |
| Channels on `ma` | `write_channel(channel, value)`, `wait_external_output(channel, options?)`, `get_external_outputs(options?)` |

Use the exact `def_name` from `ma.list_module_definitions()`, such as `modular_agent_core::channel_module::ExternalChannelInModule`.
The optional layout takes `x`, `y`, `width` and `height`. Pass module objects from the same
patch to `connect` and `disconnect`. Patch fields (`id`, `name`, `running`) and module fields
(`id`, `patch_id`, `spec`) are snapshots. Read them again after edits. To resume in a later
invocation, return `patch.id` and use `await ma.get_patch(id)`. Failures reject the promise.

The `ma` object is specific to MCP. Inside a patch, define `async process(port, value) { … }`
in the Script module and send values with `await this.output(port, value)`. You can define
`start()` and `stop()` and keep state on `this` between inputs.

Each invocation gets fresh JavaScript state. It has the same access to live patches as
the individual tools, including edits, saves and module side effects. Only connect trusted
agents. Scripts cannot invoke `run_script` recursively or change global settings.

For a complete test, pass the contents of [echo.js](../../examples/control/echo.js) as
`source` and a unique patch name in `input.name`. It creates two modules, connects and
starts them, checks two messages and stops the patch. Run the same example locally with
`cargo test -p modular-agent-cli --test control control_example`.

`await ma.wait_external_output(channel)` returns the next record (`seq`, `time_ms`,
`channel`, `value`) captured since the start of `run_script`. Each invocation keeps
one cursor per channel. With `since_seq` omitted or `null`, concurrent waits on the
same channel take successive records in call order, even in `Promise.all`.
Only a successful wait advances the cursor.

Pass `{since_seq: n}` to read the first retained record on that channel with `seq > n`.
This bypasses the queue and leaves the cursor unchanged. The `timeout_ms` option
(default 3000 ms) includes time spent in the queue. Use unique channels. The bounded
history is shared with `get_external_outputs`.

The response contains `result`, `error` and `operations`. Each submitted call reports
`completed`, `failed`, `partial` (a change survived an error), `interrupted` (check the
live state) or `not_started`. Check `message` for warnings and caught errors. Uncaught
failures and the session deadline (default 30 seconds) return an MCP error result with
the same report. Explicit MCP cancellation discards the reply, so the server logs
operation statuses at INFO. Changes persist. Cancellation and deadlines can interrupt
even a `finally` block. Use `list_patches` and `stop_patch` to check and stop a running patch.

## Documentation

- API documentation: [docs.rs/modular-agent-core](https://docs.rs/modular-agent-core)
- Project documentation: [modular-agent.github.io/docs](https://modular-agent.github.io/docs/)

## Related Repositories

### Applications

- [modular-agent-desktop](https://github.com/modular-agent/modular-agent/tree/main/apps/desktop) - Visual patch editor (Tauri 2 + Svelte 5)
- [modular-agent-cli](https://github.com/modular-agent/modular-agent/tree/main/apps/cli) - `ma` command-line patch runner

### In-tree Module Libraries

- [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) - Standard utility modules

Many more module libraries — web, messaging, media, databases — live in their own repositories; see the [full list](https://github.com/modular-agent/modular-agent#module-libraries).

### Plugins

- [tauri-plugin-modular-agent](https://github.com/modular-agent/modular-agent/tree/main/crates/tauri-plugin-modular-agent) - Tauri plugin bridge

## License

Licensed under the [Apache License, Version 2.0](https://github.com/modular-agent/modular-agent/blob/main/LICENSE_APACHE-2.0).
