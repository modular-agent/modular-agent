# custom_modules

Out-of-tree module crates live here as plain git clones. Everything in this
directory except this README is ignored by git.

The wizard offers exactly the crates that are cloned here, so cloning is the
first step. Clone into this directory, keeping the repository name as the
directory name:

```sh
cd custom_modules
git clone https://github.com/modular-agent/modular-agent-lifelog.git
```

Then run the wizard for the app that should link it, and the clone becomes a
path dependency of that app — and, through it, a member of this workspace:

```sh
cargo run --manifest-path tools/ma-config/Cargo.toml -- desktop   # or: cli
```

A clone that no app selects is inert; cargo never looks at it. Each module repo
depends on `modular-agent-core` by path, so there is exactly one linked copy of
core and one `inventory` module registry.

## Recommended module repositories

These first-party repositories are a good starting set; each clones from
`https://github.com/modular-agent/<repository>.git`:

| Repository | Modules |
| --- | --- |
| `modular-agent-lifelog` | Screen capture, window tracking modules |
| `modular-agent-mattermost` | Mattermost messaging modules |
| `modular-agent-monty` | Monty script modules |
| `modular-agent-slack` | Slack messaging modules |
| `modular-agent-sqlx` | SQL database modules (PostgreSQL, MySQL, SQLite) |
| `modular-agent-web` | Web/HTTP, scraping, search, YouTube modules |
| `modular-agent-zapcode` | ZapCode TypeScript script modules |

Nothing here is limited to that organization: any repository holding a module
crate can be cloned into this directory, and the wizard offers every subdirectory
that has a `Cargo.toml`.

## ma-registry.yaml

A module repository describes itself to the wizard with an `ma-registry.yaml`
at its root — the catalog entry lives with the crate, not in this repository:

```yaml
name: modular-agent-lifelog
description: Screen capture, window tracking modules
available_features:
  - application
  - screen
default_features:
  - application
  - screen
default_for: [desktop]
```

- `name` — must match the directory name of the clone.
- `description` — the one line shown next to the entry in the wizard.
- `available_features` — Cargo features the wizard offers to select.
- `default_features` — the selection a fresh configuration starts from.
- `default_for` — apps (`desktop`, `cli`) that pre-select the crate.
- `conflicts` — crates that cannot be linked together, as
  `- with: <crate>` plus a `reason` and an optional `platform`.
- `native_libs` — shared libraries the crate links dynamically and the apps
  have to ship, as `- name: <lib>` (`duckdb` for `duckdb.dll` /
  `libduckdb.so` / `libduckdb.dylib`) plus optional `unless_features`, the
  features that make it unnecessary (a static build). The crate's build script
  copies the library next to the executables (`target/<profile>/`) and to
  `target/native-libs/`; from this entry ma-config writes the desktop app's
  `tauri.<platform>.conf.json`, which puts it in the installers. The CLI's
  Dockerfile installs whatever `target/native-libs/` holds.

Every field except `name` and `description` is optional. A clone without an
`ma-registry.yaml` still shows up: the wizard falls back to `name` and
`description` from its `Cargo.toml` `[package]`, with no feature selection and
no conflict checks.
