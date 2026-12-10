# CLAUDE.md

See root CLAUDE.md for common module development patterns.

## Overview

The `ma` binary: `ma serve` runs a workspace's auto-start patches as a server process, `ma run` wires one patch to stdin/stdout, `ma check` validates patch files without running them. User-facing docs are in `README.md`.

## Build Commands

```bash
# Build (modules are configured by ma-config wizard)
cargo build -p modular-agent-cli

# Run a patch / serve a workspace
cargo run -p modular-agent-cli -- run <patch.json>
cargo run -p modular-agent-cli -- serve --workspace ../../examples/workspace --listen 127.0.0.1:8080

# Tests (unit + tests/workspace_test.rs, which runs the binary against examples/workspace
# with MA_CONFIG_DIR set, so the developer's ~/.modular_agent is never read)
cargo test -p modular-agent-cli

# Configure modules with the ma-config wizard
cargo run --manifest-path ../../tools/ma-config/Cargo.toml -- cli

# Container image (from the repository root)
docker build -f apps/cli/Dockerfile -t modular-agent .
```

## Usage

```
ma [--log-format text|json] [--settings <file-or-json>] serve --workspace <dir> [--listen <addr:port>] [--allowed-host <host>]... [--shutdown-timeout 5s]
ma [--log-format text|json] [--settings <file-or-json>] run <patch> [--workspace <dir>] [-i <input>] [-o <output>] [--json] [--drain <duration>] [same server options]
ma check <path>...
```

Option tables and examples are in `README.md`.

## Behavior

- **Startup order** (`host.rs`): logger → `ModularAgent::init` → event-to-log task (subscribed before any patch starts) → workspace (`Workspace::open` with `user_config_dir()` and the `--settings` value as overrides, then `apply_global_configs`; **every warning but `UnknownModule` is fatal**, whatever source it comes from, unlike the desktop app, and is logged with the file it comes from, or `--settings` — a module missing from this build is expected, since builds select different modules, so it is only logged: at warn for workspace settings and `--settings`, at debug for user settings, which serve every build on the machine) → `set_saved_store` with a `DirSavedStore` on `<workspace>/.modular_agent/saved` (written only by modules of named patches, so `ma run <file>` creates nothing) → `set_current_dir` into the workspace (with `--workspace` only) → register `<workspace>/.modular_agent/mcp.json`'s MCP tools (skipped when absent; any failure is fatal) → bind `--listen` → subcommand opens/starts patches. Binding before patches start means a port conflict leaves nothing running; a failure after MCP registration calls `ModularAgent::shutdown` first, because rmcp kills a dropped child from a spawned task the exiting runtime may never run.
- **Workspace**: a directory given with `--workspace` must already contain `.modular_agent/`, otherwise `ma` exits with "... is not a workspace"; the patch argument of `ma run` is then a patch name in `<dir>/.modular_agent/patches/`. `ma run <file>` without `--workspace` treats the current directory as the workspace for settings: the user's `settings.json`, `./.modular_agent/settings.json` and `./.modular_agent/mcp.json` apply if present, and the patch argument stays a file path.
- **Settings**: user `settings.json` < workspace `settings.json` < `--settings` (global option: a JSON object or the path of a file holding one, never written to a file; `auto_start_patches` in it is an error). `ma` reads `mcp_server` but does not act on it.
- **Working directory**: with `--workspace`, the cwd moves into the workspace and relative paths in patches resolve against it (same rule as the desktop app). `ma run <file>` without `--workspace` keeps the caller's cwd.
- **Shutdown** (`Host::shutdown`): `McpServerHandle::stop` (ends SSE sessions, otherwise the graceful shutdown waits on them) → HTTP graceful shutdown → `ma.shutdown(--shutdown-timeout)` → event-to-log task drains what is queued. Signals: SIGTERM/SIGINT on unix, Ctrl+C on Windows.
- **`serve`**: any auto-start failure stops what started and exits 1 (restarts are the orchestrator's job). `/healthz` is 503 until the patches run.
- **`run`**: EOF starts shutdown immediately, which can cut off in-flight values; `--drain` keeps forwarding outputs for a while first. `--json` parses each line as JSON (malformed lines are logged and skipped).
- **`check`** (`check.rs`): only `ModularAgent::init` — no workspace, settings, MCP or message loop. Loading (`add_patch_raw`) logs a module it cannot build and never looks at port names, so a patch with either still loads and runs. Each module is built with `ModularAgent::resolve_module_spec` rather than compared with its definition, because modules with numbered ports and configs (Switch, Match, ...) generate them in `new()` from `n`; the built spec's `inputs` / `outputs` / `configs` are what connections and config keys are checked against (same handle rule as the MCP server's `add_connection`). Problems go to stdout as `<file>: <problem>`, the summary error to stderr.
- **Listening**: `/healthz` + `mcp_router` + core's `http_router` (the routes linked crates register: the llm crate's `/v1`, under the same token and allowed hosts) on one axum Router, only with `--listen` (the `mcp_server` settings are the desktop app's). Beyond loopback, `MA_TOKEN` is required (env only, never a flag) and becomes the MCP bearer token; `--allowed-host` extends rmcp's loopback-only Host check.

## Logging

- stderr only; stdout is `ma run`'s output channel. `logging.rs` installs a `tracing` subscriber (`tracing-subscriber`'s fmt layer behind an `EnvFilter`); the libraries' `log` records reach it through `tracing-log`, and the CLI's own code uses the `tracing` macros. Default filter `warn,modular_agent::=info,modular_agent::trace=off` (directives are target prefixes, so this excludes `modular_agent_core::*` and rmcp); `RUST_LOG` overrides.
- Core's execution trace (`modular_agent::trace`, see core's CLAUDE.md) is off by default: `RUST_LOG=warn,modular_agent::=info,modular_agent::trace=debug` shows each value a module takes and emits, tool calls and LLM requests (`=info` leaves out the values). A span is written as a `close` line when it ends, with what was recorded on it by then; the lines written inside a span carry its fields.
- `events.rs` converts core events: `modular_agent::events` for lifecycle/errors (info/error), `ChannelUpdated` (debug; a patch's own channels carry `patch`), `ModuleIn` and `ModuleOut` (trace); `modular_agent::patch` for Log node records at the node's level. The `match` has no wildcard arm — the events that are not logged are listed — so a variant added to core does not compile here until it is given a place. Records carry `patch` (name, or id when unnamed) and `module` (id) as fields. The module→patch index is built from patch specs under the **patch** lock only — a Log node emits while holding its module lock, so locking modules would stall the log.
- `--log-format json` (`logging.rs`): one object per line, `timestamp` / `severity` (`WARNING`, not `WARN`, for Cloud Logging; Trace → `DEBUG`) / `message` / `target`, then the fields flattened: those of the enclosing spans (outermost first, with `span` naming the innermost), then the event's own, a later one replacing an earlier one of the same name. Numbers and booleans stay JSON numbers and booleans. A span's `close` line carries its timings as `busy_ms` / `idle_ms`, numbers of milliseconds (the text format writes `time.busy` / `time.idle` with a unit). Written field by field because `serde_json::Map` sorts keys and enabling `preserve_order` would change map ordering workspace-wide.

## Module Selection (ma-config)

Module crates are managed by the `ma-config` TUI wizard at the workspace root (`tools/ma-config/`), shared with the desktop app. Run it as `ma-config cli`. The wizard:

1. Selects which module crates to include
2. Selects per-crate Cargo features via MultiSelect (modules with `available_features` in their catalog entry)
3. Generates `Cargo.toml` dependencies and `src/modules.rs`

- Out-of-tree crates are linked from `custom_modules/<name>` at the workspace root (gitignored, cloned by hand), and only clones that are present are offered. The wizard fails pointing at `custom_modules/README.md` when a selected clone has gone missing, and with a fix-up message when a clone still depends on `modular-agent-core` from crates.io — a second copy of core means a second `inventory` registry and no visible modules.
- `modular-agent-core` is in-tree and always linked with the `mcp-server` feature; it is not selectable.
- In-tree modules (std / llm) are emitted as path dependencies; a feature override adds `default-features = false`. They have no `[workspace.dependencies]` entry: cargo ignores a member's `default-features = false` unless the workspace entry sets it, and an entry that sets it would strip the defaults from every plain `workspace = true` line.
- The catalog has two halves: `tools/ma-config/registry.yaml` holds the in-tree modules only (std / llm; override the path with `--registry <path>`), and every out-of-tree crate is read from the `ma-registry.yaml` at the root of its own clone under `custom_modules/`. The wizard scans that directory and merges both halves by name.
- `registry.yaml`'s root is `Registry { modules: [...] }`, a per-repo `ma-registry.yaml` is a single module at the root; both use `#[serde(deny_unknown_fields)]`. Optional module fields (`default_for`, `available_features`, `default_features`, `conflicts`) can be omitted, and a per-repo file's `name` must match its directory name. A clone with no `ma-registry.yaml` falls back to `name` / `description` from its `Cargo.toml` `[package]`.

Configuration is saved to `apps/cli/ma-config.toml` (gitignored), with local paths relative to the workspace root. Configs written before the monorepo are rejected rather than reinterpreted.

- `--config <path>` replaces that file for loading, saving and the conflict check (relative to the cwd); `apps/cli/ma-config.cloud.toml` is the committed container profile. `--apply` never rewrites the file it read (that only dropped comments). `cargo update` runs only with `--update`; by default `Cargo.lock` keeps its entries and the next build adds only what the selection needs, which is how the Docker build keeps the committed lock.
- Codegen always emits core with `mcp-server`, `mcp-http-client` and `workspace` (`AppKind::core_features`); both apps need all three.

- `crate_features` in `ma-config.toml` is `Option<Vec<String>>`: `None` (or omitted) = use crate defaults, `Some([])` = disable all features, `Some([...])` = explicit override with `default-features = false`.
- When the user's feature selection matches the crate's `default_features`, it is stored as `None` (no redundant output).
- TLS backend defaults to rustls where a crate offers the choice; a `default-tls` feature is available for native TLS.

Conflicts declared in each crate's `ma-registry.yaml` are checked against the union of both apps' selections, because the workspace resolves dependencies once for all members.

## Architecture

The CLI uses the `inventory` crate's compile-time registration. Each module crate is linked via `use` imports in `src/modules.rs` (auto-generated by ma-config), which causes `#[modular_agent]` registrations to be included in the binary. `ModularAgent::init()` then collects all registered modules.

## Files

- `src/main.rs` - clap subcommands and dispatch
- `src/host.rs` - shared startup/shutdown, `--listen` (`/healthz`, `/mcp`, module routes), signals
- `src/serve.rs`, `src/run.rs`, `src/check.rs` - the subcommands
- `src/logging.rs` - tracing subscriber setup and the JSON line format
- `src/events.rs` - core events → log records
- `src/modules.rs` - Module crate imports (auto-generated by ma-config)
- `tests/workspace_test.rs` - runs the binary against a copy of `examples/workspace`, with `MA_CONFIG_DIR` set to a directory that does not exist so it never reads the developer's `~/.modular_agent`
- `Dockerfile` - image build; `ma-config.cloud.toml` - the module selection it applies (committed, unlike `ma-config.toml`)
- `Cargo.toml` - Dependencies (managed by ma-config)
- `../../tools/ma-config/` - TUI wizard, shared with the desktop app
