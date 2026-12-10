# CLAUDE.md

This file provides guidance to Claude Code when working with code in this repository.

## Project Overview

Modular Agent composes modules into an agent through JSON patches.
Each module is a processing unit with ports and a config; a patch wires them into a running workflow.

This repository is the monorepo holding the engine, the module libraries every app needs,
both applications, and the build configurator. Module libraries that only some builds
need live in their own repositories under `github.com/modular-agent` and are cloned into
`custom_modules/` to build.

## Repository Structure

Out-of-tree module packages (separate repositories): sqlx, duckdb, mongodb, slack,
mattermost, lifelog, monty. Also separate:
`modular-agent-com` (homepage), `modular-agent-chatvrm` (avatar chat),
`modular-agent-doc` (documentation site), `browsing-recorder` (browser extension).

## Workspace Layout

- **One workspace, one `Cargo.lock`.** Both apps and every `custom_modules/` clone are
  workspace members, so the whole build resolves once.
- **One version for every in-tree crate.** All crates and both apps take
  `version.workspace = true` from `[workspace.package]`, and the npm packages that
  track them (the plugin's `tauri-plugin-modular-agent-api`, the desktop app's
  `package.json` and `tauri.conf.json`) carry the same number. `[workspace.dependencies]`
  carries `version` + `path` for macros, core and the plugin, so in-tree builds use the
  path and a published crate records the version — bump those alongside
  `workspace.package`. std and llm have no entry there: the apps take them as path
  dependencies, written by ma-config, so a feature selection can turn their defaults off.
- **Out-of-tree modules live in `custom_modules/`** (gitignored, cloned by hand). Cargo
  makes a path dependency inside the workspace directory a member automatically, so
  selecting one in ma-config needs no `members` entry and no `[patch]`. Each clone
  depends on core by path (`../../crates/modular-agent-core`), which keeps a single copy
  of core in the graph — two copies mean two separate `inventory` registries, and modules
  registered in one are invisible to the other. ma-config errors out on a missing clone
  or on one still depending on the crates.io core.
- **`tools/ma-config` is excluded from the workspace** so it still builds when an app
  manifest points at a `custom_modules/` clone that is missing or broken.

## Build Commands

```bash
# Whole workspace
cargo check --workspace --all-targets
cargo test --workspace --all-features
# On Windows, tauri-build statically links the VC runtime by dropping an empty
# msvcrt.lib into the desktop's OUT_DIR, and cargo hands every build script's link
# search path to doctests — so other crates' doctests fail to link. Test the desktop
# app separately there:
cargo test --workspace --all-features --exclude modular-agent-desktop
cargo test -p modular-agent-desktop

# One package — always use -p for release artifacts. The v2 resolver unifies
# features across packages built together, so --workspace release builds can
# enable features an app does not want.
cargo build -p modular-agent-cli --release

# Desktop app
cd apps/desktop && npm install && npm run tauri dev

# Format and lint
cargo fmt -p <package>
cargo clippy -p <package>

# Module selection wizard (writes apps/<app>/ma-config.toml)
cargo run --manifest-path tools/ma-config/Cargo.toml -- desktop
cargo run --manifest-path tools/ma-config/Cargo.toml -- cli

# Generate title SVG (font: Funnel Display SemiBold, default size 30)
# apps/desktop uses --size 48
cd crates/modular-agent-core
uv run scripts/text_to_title.py \
    --font-file <path-to-FunnelDisplay-SemiBold.ttf> \
    --text "modular agent" [--size 48] \
    -o ../../<path>/doc/images/modular_agent_title.svg
```

## Module Development

The `#[modular_agent]` macro pattern, doc-comment rules for module descriptions, UI
hints, config types, lifecycle methods, error handling, and the DB connection caching
pattern are documented in the `module-development` skill
(`.claude/skills/module-development/SKILL.md`). Load it before writing or reviewing
modules.

## Dependencies

Shared external dependencies live in `[workspace.dependencies]`; crates whose feature
sets diverge (tokio, reqwest) keep their own entries.

## Formatting

The repository is fully formatted. Keep it that way — an unformatted edit shows up as
noise the next time the file is opened in an editor with format-on-save.

- **Rust**: `cargo fmt` (edition 2024).
- **JS / TS / Svelte / CSS**: prettier. `apps/desktop` and
  `crates/tauri-plugin-modular-agent` each carry a `.prettierrc` (printWidth 100, svelte
  plugin, import sorting) and a `.prettierignore`. Generated code is excluded: build
  output, `src-tauri/gen/`, and the shadcn-svelte components under
  `src/lib/components/ui/` — never format those, the CLI regenerates them.
- **Format only the files you changed.** A repo-wide `prettier --write` / `cargo fmt` is
  unnecessary and buries the real diff.
- Install the formatting hook in a new clone with:

  ```sh
  cp ~/.git-hooks/pre-commit .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit
  ```

  It formats staged files, leaves partially-staged files alone and names them instead —
  format those by hand. Bypass with `git commit --no-verify`.
- **Formatting-only commits** are recorded in `.git-blame-ignore-revs`. Enable it once
  per clone: `git config blame.ignoreRevsFile .git-blame-ignore-revs`. When you make a
  new formatting-only commit, append its full 40-char SHA to that file.

## Tags

Since 0.32.0 every crate shares one version, so a release gets a single `vX.Y.Z` tag.
Earlier releases carry per-component prefixed tags (`core-v0.31.0`, `std-v0.21.0`,
`llm-v0.19.0`, `plugin-v0.22.0`, `desktop-v0.23.0`, `cli-v0.8.0`, …), and historical
`web-v*` tags remain from when `modular-agent-web` was in-tree.

## See Also

- `.claude/skills/module-development/SKILL.md` - Module development patterns
- `crates/modular-agent-core/CLAUDE.md` - Core engine details, Value types
- `crates/modular-agent-std/CLAUDE.md` - Standard utility modules
- `crates/modular-agent-llm/CLAUDE.md` - LLM integration modules
- `apps/desktop/CLAUDE.md` - Desktop app architecture, ma-config
- `apps/cli/CLAUDE.md` - CLI runner
- `../modular-agent-com/design-brief.md` - Homepage design brief (Japanese)
