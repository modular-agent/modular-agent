# modular-agent-cli

CLI runner for [Modular Agent](https://github.com/modular-agent) patches. `ma serve` keeps a workspace's patches running as a server process (logs, health check, signals, MCP); `ma run` wires one patch to stdin/stdout.

## Build

From a checkout of the monorepo:

```bash
cargo build -p modular-agent-cli
```

The `ma` binary lands in the workspace-level `target/` directory at the repository root.

### Custom Configuration with ma-config

`ma-config` is a TUI wizard that lets you select which module crates to include and which Cargo features they build with. Module crates from outside this repository are linked from `custom_modules/<name>` at the repository root, and only clones that are already there are offered — see `custom_modules/README.md` for the list of module repositories and the `git clone` commands.

```bash
cargo run --manifest-path tools/ma-config/Cargo.toml -- cli
```

The wizard generates `apps/cli/Cargo.toml` dependencies and `apps/cli/src/modules.rs` based on your selections. Configuration is saved to `apps/cli/ma-config.toml` for subsequent runs.

`--config <path>` applies a different selection file instead, such as the committed profile for the container image:

```bash
cargo run --manifest-path tools/ma-config/Cargo.toml -- cli --apply --config apps/cli/ma-config.cloud.toml
```

`Cargo.lock` is left as it is apart from what the selection adds on the next build; pass `--update` to run `cargo update` afterwards.

## Workspaces

A workspace is any directory with a `.modular_agent/` in it: `ma serve` runs from one and the desktop app edits one (the home directory, unless it is started with `--workspace`). The user's settings in `~/.modular_agent/` are the base for every workspace:

```text
~/.modular_agent/     # the user's config directory (the MA_CONFIG_DIR environment variable replaces it)
  settings.json       # user settings: the base for every workspace
  models.json         # the user's LLM providers (optional)

<workspace>/
  .modular_agent/
    settings.json     # workspace settings: override the user's key by key
    patches/          # patch JSON files; a "/" in a patch name is a subfolder
    mcp.json          # MCP servers whose tools LLM modules can call (optional)
    models.json       # LLM providers: endpoints, API keys, model limits (optional)
    saved/            # values modules keep across restarts (written while patches run)
  data/               # conventional place for files patches write
```

```json
{
  "modules": { "<def_name>": { "<key>": "<value or ${VAR}>" } },
  "mcp_server": { "enabled": true, "port": 8765, "token": "..." },
  "auto_start_patches": ["bugs/triage", "digest"]
}
```

```json
{
  "providers": {
    "openai": { "apiKey": "${OPENAI_API_KEY}" },
    "lmstudio": { "baseUrl": "http://localhost:1234/v1", "api": "openai-completions" }
  }
}
```

- Settings come from three sources, lowest precedence first: the user's `settings.json`, the workspace's, and the `--settings` option. All three have the format above, and an unknown top-level key is an error. The home directory is a workspace like any other: its `.modular_agent/` is the user's config directory, so there the user settings and the workspace settings are one file.
- `modules` maps a module's definition name to its global configs. A higher source overrides a lower one per module and key (the value itself is replaced whole), and a key no source sets has the module's default. `${VAR}` in a value is replaced from the environment, so secrets stay out of the file; only the value that wins is expanded, so a variable referenced by an overridden value does not have to be set. An unset variable or an unknown key stops `ma` from starting, whichever source it is in, and the error names the file (or `--settings`). Settings for a module this build does not include (a desktop-only one, say) are skipped, since builds select different modules: with a warning for workspace settings and `--settings`, at debug level for user settings, which serve every build on the machine.
- `mcp_server` configures the built-in MCP server of the desktop app, overridden field by field; `token` may contain `${VAR}`. `ma` reads these keys but does not act on them: it listens only with `--listen` and takes its token from `MA_TOKEN`.
- `auto_start_patches` is read only from the workspace's own `settings.json`, because the names refer to the `patches/` next to that file. The user's list is used only when the home directory is the workspace, and `--settings` cannot set it.
- `models.json` configures the LLM modules ([format](../../crates/modular-agent-llm/README.md#modelsjson)). `~/.modular_agent/models.json` is read as well; a provider defined in the workspace's file replaces the one with the same ID there. `${VAR}` in `apiKey` is the only way the environment reaches it — `OPENAI_API_KEY` and the like are not read on their own.
- `mcp.json` lists MCP servers in the Claude Desktop format (`mcpServers`, each with `command` / `args` / `env` or `url` / `headers`). `ma` starts them before any patch and registers their tools as `<server>__<tool>`, with characters the LLM APIs reject replaced by `_` (a server `files` with a tool `read_file` gives `files__read_file`, which an LLM module's `tools` pattern such as `files__.*` selects). A server that fails to start stops `ma` from starting; the servers stop when `ma` exits.
- `saved/` holds the values modules keep across restarts, such as the conversation a Responses module continues, one file per value under the patch's name. Several `ma` processes can run on one workspace as long as they do not run the same instance of the same patch. Deleting a patch's folder there makes its modules start from their initial values; a patch given to `ma run` as a file path has no name and saves nothing.
- Relative paths in patches (for example `data/journal.jsonl`) resolve against the workspace.

[examples/workspace](../../examples/workspace) is a small workspace to try both commands with.

## Usage

```bash
ma [--log-format text|json] [--settings <file-or-json>] serve --workspace <dir> [server options]
ma [--log-format text|json] [--settings <file-or-json>] run <patch> [--workspace <dir>] [-i <input>] [-o <output>] [--json] [--drain <duration>] [server options]
ma check <path>...
```

### Global options

| Option | Default | Description |
| --- | --- | --- |
| `--log-format` | `text` | Log format on stderr: `text` or `json` (see [Logs](#logs)) |
| `--settings` | none | Settings that override every `settings.json`: a JSON object, or the path of a file holding one. They are never written to a file |

```bash
ma --settings ./staging.json serve --workspace ./my-workspace
ma --settings '{"modules":{"<def_name>":{"<key>":"<value>"}}}' run --workspace ./my-workspace digest
```

### ma serve

Applies the settings in effect for the workspace, starts its `auto_start_patches`, and runs until SIGTERM or SIGINT, then stops the patches gracefully. It exits with an error if a setting cannot be applied or a patch fails to start, leaving restarts to the orchestrator.

`--workspace` must name a directory that already contains `.modular_agent/`; otherwise `ma` exits with an "is not a workspace" error.

### ma run

Runs one patch with stdin/stdout wired to its external channels, until stdin ends.

| Argument | Default | Description |
| --- | --- | --- |
| `patch` | (required) | Patch name in `<dir>/.modular_agent/patches/` with `--workspace`, otherwise a patch file path |
| `--workspace` | none | Run in this workspace, which must already contain `.modular_agent/`: apply its settings and resolve relative paths against it (its auto-start list is not used). Without it, the current directory is the workspace for settings: the user's `settings.json`, `./.modular_agent/settings.json` and `./.modular_agent/mcp.json` apply if present, and the working directory stays where it is |
| `-i, --input` | `input` | External input channel fed one value per stdin line |
| `-o, --output` | `output` | External output channel written to stdout |
| `--json` | off | Read and write one JSON value per line, so values keep their types; otherwise lines are strings and non-string outputs print as JSON |
| `--drain` | none | Keep writing outputs this long after stdin ends (e.g. `2s`), for patches that answer asynchronously |

```bash
echo "Hello" | ma run ./patch.json
cat data.txt | ma run ./patch.json -i query -o result --drain 2s > out.txt
echo '"{\"a\": 1}"' | ma run --workspace examples/workspace --json --drain 1s -i parse -o parsed parse | jq .a
```

### ma check

Checks patch files against the modules linked into this build, without running them. Each argument is a patch file, or a directory searched recursively for `*.json`.

Loading a patch only fails on JSON that is not a patch; everything else is accepted and then does nothing. `ma check` reports those cases, one per line on stdout, and exits with an error if there is any:

- a `def_name` this build does not link
- a config key the module does not have
- a connection from or to a module id that is not in the patch
- a connection from a port that is not one of the module's outputs or `err`, or to one that is neither an input nor a `config:<key>` handle

```bash
ma check ./my-workspace/.modular_agent/patches
# patches/digest.json: connection 3.text -> 4.value: "text" is not an output of modular_agent_std::string::TemplateStringModule (outputs: string, err)
# Error: 1 of 4 patch(es) have problems
```

Ports and configs are those each module has when built from the file. A module with numbered ports (Switch, Match and the like) has as many as its `n` says, so a wire to a port that only appears once `n` is raised at run time is reported.

### Server options

| Option | Default | Description |
| --- | --- | --- |
| `--listen` | off | Serve `/healthz`, `/mcp` and `/v1` on this address (e.g. `127.0.0.1:8080`) |
| `--allowed-host` | none | Extra `Host` header accepted by `/mcp` and `/v1` when clients reach them by a name other than loopback (repeatable) |
| `--shutdown-timeout` | `5s` | Time allowed for patches to stop on shutdown |

- `/healthz` answers 200 once the patches are running and 503 before that.
- `/mcp` is the built-in MCP server, for agents such as Claude Code. Listening beyond loopback requires the `MA_TOKEN` environment variable, and `/mcp` then requires `Authorization: Bearer <MA_TOKEN>`. The token is read from the environment so it never appears in a process listing.
- `/v1` is the OpenAI-compatible Chat Completions endpoint of the patches that have a Chat Completions Listener (in builds with the LLM modules), for chat UIs; see the [LLM modules README](../../crates/modular-agent-llm/README.md#serving-a-patch-to-a-chat-ui-chat-completions-endpoint). `MA_TOKEN` is its API key as well.

### Logs

Logs go to stderr; stdout carries only `ma run`'s output. `--log-format json` writes one object per line in a shape cloud log pipelines read without configuration:

```json
{"timestamp":"2026-10-04T03:52:57.365Z","severity":"INFO","message":"heartbeat 1","target":"modular_agent::patch","patch":"heartbeat","module":"3"}
```

`RUST_LOG` sets the filter; the default is `warn,modular_agent::=info,modular_agent::trace=off`. Patch and module lifecycle, errors and outputs are logged under `modular_agent::events` (outputs at debug level), and the records of Log nodes placed in a patch under `modular_agent::patch`.

To follow a run value by value, turn on the execution trace:

```bash
RUST_LOG=warn,modular_agent::=info,modular_agent::trace=debug ma run my-patch
```

It logs each value a module takes and emits, tool calls and LLM requests under `modular_agent::trace`, with the patch, node and instance they belong to — including the calls of a Custom Tool, whose instance is gone once the call returns. `modular_agent::trace=info` leaves out the values.

## Container

[Dockerfile](Dockerfile) builds an image running `ma serve` on `/workspace` (a volume) and `0.0.0.0:8080`, with JSON logs. Build it from the repository root; it clones the out-of-tree module crates selected by `ma-config.cloud.toml`:

```bash
docker build -f apps/cli/Dockerfile -t modular-agent .
docker run -e MA_TOKEN=... -e OPENAI_API_KEY=... -p 8080:8080 -v ./my-workspace:/workspace modular-agent
```

The directory mounted on `/workspace` must be a workspace: `.modular_agent/` (`settings.json`, `patches/`) inside it, and `data/` at its root.

`OPENAI_API_KEY` reaches the LLM modules only through a `"apiKey": "${OPENAI_API_KEY}"` in the workspace's `.modular_agent/models.json`.

`docker stop` sends SIGTERM, which stops the patches gracefully.

## Module Plugins

The default build includes the module crates that live in this repository:

| Crate | Description |
| --- | --- |
| [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) | Standard (timer, template, file, etc.) |
| [modular-agent-llm](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-llm) | LLM (OpenAI, Claude) |

More module packages — web scraping, Slack and Mattermost messaging, SQL databases, screen capture, script modules, and others — live in their own repositories. Clone the ones you want into `custom_modules/` at the repository root and select them with the `ma-config` wizard (see above); [custom_modules/README.md](../../custom_modules/README.md) lists the repositories.

## Development

### Adding Custom Modules

A custom module package describes itself with an `ma-registry.yaml` at the root of its own repository:

```yaml
name: my-custom
description: My custom modules
```

Clone the package into `custom_modules/my-custom` — the directory name has to match `name` — and re-run `ma-config`, which scans `custom_modules/` and offers every clone it finds. `available_features`, `default_features`, `default_for` and `conflicts` are optional; see `custom_modules/README.md` for the full schema and for the module repositories published under `modular-agent`.

## License

Apache-2.0
