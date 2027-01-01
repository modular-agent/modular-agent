# custom_modules

> [!WARNING]
> **Existing external modules do not work with 0.37.0.** Both apps use the bundled
> `std` and `llm` packages. The installers no longer clone external repositories
> or apply saved module selections.

## Upgrading an existing installation

A previous selection can leave path dependencies in the CLI or Desktop
`Cargo.toml`. Cargo resolves both apps together, so a dependency in either
manifest can block both builds. Removing `ma-config.toml` alone leaves those
dependencies in place.

Keep the old clone and its configuration. Run the [installer](../README.md#quick-install)
from a new empty directory, or pass `--dir modular-agent-clean` on macOS/Linux
or `-Dir modular-agent-clean` on Windows. Do not copy the old manifests or
reapply the saved selection. Unselected clones can stay where they are.

## For module maintainers

Git ignores everything here except this README. The build configurator
discovers subdirectories with a `Cargo.toml`. Each selected crate becomes
a path dependency of the app and must use the same local
`modular-agent-core` as the rest of the workspace.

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
