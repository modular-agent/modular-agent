<div align="center">

<img alt="Modular Agent" width="150" height="150" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/crates/modular-agent-core/doc/images/Square150x150Logo.png">
<br/>
<br/>

<img alt="Modular Agent" width="343" height="60" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/apps/desktop/doc/images/modular_agent_title.svg">
<br>
<br>

![Developer Preview](https://img.shields.io/badge/Status-Developer_Preview-orange)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE_APACHE-2.0)
[![Crates.io](https://img.shields.io/crates/v/modular-agent-core.svg)](https://crates.io/crates/modular-agent-core)
[![Documentation](https://docs.rs/modular-agent-core/badge.svg)](https://docs.rs/modular-agent-core)

![Tauri 2](https://img.shields.io/badge/Tauri_2-24C8D8?logo=tauri&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-DEA584?logo=rust&logoColor=white)
![Svelte 5](https://img.shields.io/badge/Svelte_5-FF3E00?logo=svelte&logoColor=white)
![Windows](https://img.shields.io/badge/-Windows-0078D4?logo=windows&logoColor=white)
![macOS](https://img.shields.io/badge/-macOS-000000?logo=apple&logoColor=white)
![Linux](https://img.shields.io/badge/-Linux-FCC624?logo=linux&logoColor=black)

[English](README.md) | [日本語](README_ja.md)

</div>

> [!WARNING]
> **Breaking changes in 0.37.0.** The new stream runtime and module API are incompatible with existing external packages in `custom_modules/`.
> Before running an older patch, make a copy and check that its modules and connections are still available.

Connect modules on a canvas to transform and display incoming values in real time.

<div align="center">
<img alt="Workflow Editor" width="800" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/apps/desktop/doc/images/screenshot_editor.jpg">
</div>

Modular Agent is a desktop app and Rust framework for composing modules into an agent the way you wire modules on a synthesizer. Drop modules onto a canvas, connect their ports, and flip the Run switch — values stream through the graph in real time, and a patch keeps running like a live pipeline rather than a one-shot script.

## How It Works

- **Patch** — a workflow saved as JSON: a set of modules plus the connections between them.
- **Module** — a processing unit instantiated from a module definition, with named input/output ports and a config.
- **Connection** — wires an output port to an input port. Targeting the special `config:<key>` handle streams values into a module's config instead.
- Values (`Value`) stream through the graph asynchronously; each external trigger carries a `ModuleContext` that identifies its flow across modules end to end.

Running patches can also be inspected and edited live by external AI agents (e.g. Claude Code) through the built-in [MCP server](crates/modular-agent-core/README.md#external-agent-editing-mcp-server).

Both the CLI and Desktop include JavaScript. The [JavaScript guide](examples/javascript.md) shows how to transform streams, keep state in a Script module, and control patches over MCP.

The [core README](crates/modular-agent-core/README.md) covers these concepts in depth; the [documentation site](https://modular-agent.github.io/docs/) walks through building your first patches.

## Quick Install

Install the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) (Rust, Node.js and your platform toolchain).
The installer clones `main` and asks you to choose Desktop or the `ma` CLI. Both use only the bundled modules.
A first desktop build typically takes 20–40 minutes and about 10 GB of disk space.

macOS / Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/modular-agent/modular-agent/main/scripts/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/modular-agent/modular-agent/main/scripts/install.ps1 | iex
```

To update, rerun the command from the same directory. If you previously selected external modules,
keep your existing clone and run the command from **a new empty directory**. Leave the old
`ma-config.toml` in the original clone. See [custom module compatibility](custom_modules/README.md).

## Documentation

> **Developer Preview** — pre-built binaries are not yet available; the docs walk through building from source.

- **[Documentation site](https://modular-agent.github.io/docs/)** — [Installation](https://modular-agent.github.io/docs/getting-started/installation/), [Your First Patch](https://modular-agent.github.io/docs/getting-started/first-patch/)
- [Desktop app](apps/desktop) — the visual patch editor
- [`ma` CLI](apps/cli) — run patches from the command line
- [modular-agent-core](crates/modular-agent-core) — the engine as an embeddable library ([crates.io](https://crates.io/crates/modular-agent-core) / [docs.rs](https://docs.rs/modular-agent-core))
- [tauri-plugin-modular-agent](crates/tauri-plugin-modular-agent) — embed the engine in your own Tauri app
- [Module libraries](#module-libraries)
- [CONTRIBUTING.md](CONTRIBUTING.md) / [GitHub Discussions](https://github.com/orgs/modular-agent/discussions)

## Contents

| Path | App / Crate | Description |
|---|---|---|
| [`apps/desktop`](apps/desktop) | `modular-agent-desktop` | Visual workflow editor (Tauri 2 + Svelte 5) |
| [`apps/cli`](apps/cli) | `modular-agent-cli` | `ma` command-line patch runner |
| [`crates/modular-agent-core`](crates/modular-agent-core) | `modular-agent-core` | Orchestration engine, module runtime, patch loader |
| [`crates/modular-agent-macros`](crates/modular-agent-macros) | `modular-agent-macros` | `#[modular_agent]` procedural macro |
| [`crates/modular-agent-std`](crates/modular-agent-std) | `modular-agent-std` | Standard utility modules |
| [`crates/modular-agent-javascript`](crates/modular-agent-javascript) | `modular-agent-javascript` | Embedded JavaScript interpreter |
| [`crates/modular-agent-llm`](crates/modular-agent-llm) | `modular-agent-llm` | OpenAI-compatible Chat Completions |
| [`crates/tauri-plugin-modular-agent`](crates/tauri-plugin-modular-agent) | `tauri-plugin-modular-agent` | Tauri plugin bridge (Rust + guest-js) |
| [`tools/ma-config`](tools/ma-config) | `ma-config` | Module selection / build configuration TUI |

## Module Libraries

Desktop and the CLI include two module packages.

- [modular-agent-std](crates/modular-agent-std) transforms, branches and aggregates streams and runs JavaScript.
- [modular-agent-llm](crates/modular-agent-llm) sends Chat Completions requests to OpenAI or a compatible server.

## Contributing

- ⭐ **Star to show support** — helps the project reach more people
- 🤝 Pull requests welcome — see [CONTRIBUTING.md](CONTRIBUTING.md), or start a thread in [GitHub Discussions](https://github.com/orgs/modular-agent/discussions)

## License

This project is licensed under the [Apache License, Version 2.0](LICENSE_APACHE-2.0).
