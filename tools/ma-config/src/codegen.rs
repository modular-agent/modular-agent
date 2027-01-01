use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use toml_edit::{Array, DocumentMut, InlineTable, Item, Value};

use crate::app::AppKind;
use crate::config::{BuildConfig, ModuleEntry, ModuleSource};
use crate::registry::{self, KnownModule, Registry};

/// Update the app's `Cargo.toml` with the selected modules as dependencies.
pub fn update_manifest(
    app: AppKind,
    config: &BuildConfig,
    registry: &Registry,
    root: &Path,
) -> Result<(), String> {
    let manifest_path = app.manifest_path(root);
    let original = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Failed to read {}: {e}", manifest_path.display()))?;

    let mut doc: DocumentMut = original
        .parse()
        .map_err(|e| format!("Failed to parse {}: {e}", manifest_path.display()))?;

    let deps = doc["dependencies"]
        .as_table_mut()
        .ok_or_else(|| format!("Missing [dependencies] in {}", manifest_path.display()))?;

    let stale: Vec<String> = deps
        .iter()
        .filter(|(key, _)| {
            key.starts_with("modular-agent-") || *key == "tauri-plugin-modular-agent"
        })
        .map(|(key, _)| key.to_string())
        .collect();
    for key in stale {
        deps.remove(&key);
    }

    // Core, the JavaScript interpreter and the plugin are not selectable, so they are always
    // plain workspace dependencies.
    let mut core_dep = InlineTable::new();
    core_dep.insert("workspace", Value::from(true));
    let mut core_features = Array::new();
    for feature in app.core_features() {
        core_features.push(*feature);
    }
    core_dep.insert("features", Value::from(core_features));
    deps.insert(
        "modular-agent-core",
        Item::Value(Value::InlineTable(core_dep)),
    );

    let mut add_workspace_dep = |name: &str| {
        let mut dep = InlineTable::new();
        dep.insert("workspace", Value::from(true));
        deps.insert(name, Item::Value(Value::InlineTable(dep)));
    };
    add_workspace_dep("modular-agent-javascript");
    if app.needs_plugin() {
        add_workspace_dep("tauri-plugin-modular-agent");
    }

    for module in &config.modules {
        let known = registry::find_by_name(&registry.modules, &module.name);
        deps.insert(
            &module.name,
            Item::Value(module_dep_value(app, module, known)),
        );
    }

    fs::write(&manifest_path, doc.to_string())
        .map_err(|e| format!("Failed to write {}: {e}", manifest_path.display()))
}

/// The `[dependencies]` entry for one module.
///
/// Out-of-tree modules are always path dependencies on their clone under
/// `custom_modules/`; a path inside the workspace makes the clone a workspace
/// member, so it shares this workspace's lock file and its copy of core.
fn module_dep_value(app: AppKind, module: &ModuleEntry, known: Option<&KnownModule>) -> Value {
    let custom_features = module.crate_features.as_deref();

    if let Some(known) = known.filter(|k| k.in_tree) {
        let mut dep = InlineTable::new();
        match custom_features {
            // Feature overrides cannot ride on `workspace = true`: cargo
            // ignores a member's `default-features = false` when the workspace
            // entry does not set it. Spell the path out instead.
            Some(features) => {
                dep.insert("path", Value::from(rebase(app, &known.in_tree_path())));
                dep.insert("default-features", Value::from(false));
                dep.insert("features", Value::from(feature_array(features)));
            }
            None => {
                dep.insert("workspace", Value::from(true));
            }
        }
        return Value::InlineTable(dep);
    }

    let mut dep = source_to_inline_table(app, module);
    // The wizard stores `None` when the selection equals the registry's
    // default_features. Unlike in-tree modules, where the workspace dependency
    // entry carries the right features, an out-of-tree dep line would fall back
    // to the crate's own defaults — which may differ (a crate can default to no
    // features while its catalog entry wants some enabled). Materialize the
    // registry defaults so both meanings of "default" agree.
    let features = custom_features.or_else(|| {
        known
            .map(|k| k.default_features.as_slice())
            .filter(|f| !f.is_empty())
    });
    if let Some(features) = features {
        dep.insert("default-features", Value::from(false));
        dep.insert("features", Value::from(feature_array(features)));
    }
    Value::InlineTable(dep)
}

fn feature_array(features: &[String]) -> Array {
    let mut array = Array::new();
    for feature in features {
        array.push(feature.as_str());
    }
    array
}

/// Generate the app's `modules.rs` with one import per selected module.
pub fn generate_modules_rs(app: AppKind, config: &BuildConfig, root: &Path) -> Result<(), String> {
    let modules_path = app.modules_rs_path(root);

    let mut content = String::from(
        "//! Module crate imports (auto-generated by ma-config, do not edit)\n\
         //!\n\
         //! Each `use` pulls in the crate, causing #[modular_agent] registrations\n\
         //! to be linked via the `inventory` crate.\n\n",
    );
    for module in &config.modules {
        content.push_str(&format!("use {} as _;\n", module.rust_crate_name()));
    }

    fs::write(&modules_path, content)
        .map_err(|e| format!("Failed to write {}: {e}", modules_path.display()))
}

/// Generate the desktop app's per-platform Tauri configs that ship the selected
/// modules' native libraries in the installers.
///
/// Tauri merges `tauri.<platform>.conf.json` into `tauri.conf.json`, for
/// tauri-build as well as the bundler. These files belong to ma-config: they
/// are rewritten on every run and removed when no selected module needs one.
pub fn generate_native_libs_config(
    app: AppKind,
    config: &BuildConfig,
    registry: &Registry,
    root: &Path,
) -> Result<(), String> {
    let Some(dir) = app.tauri_dir(root) else {
        return Ok(());
    };
    let libs = native_libs(config, registry);

    for platform in ["windows", "linux", "macos"] {
        let path = dir.join(format!("tauri.{platform}.conf.json"));
        if libs.is_empty() {
            if path.exists() {
                fs::remove_file(&path)
                    .map_err(|e| format!("Failed to remove {}: {e}", path.display()))?;
            }
            continue;
        }
        let content = native_libs_config(app, platform, &libs);
        fs::write(&path, content + "\n")
            .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// The libraries the selection needs, leaving out those a selected feature
/// makes unnecessary.
fn native_libs<'a>(config: &BuildConfig, registry: &'a Registry) -> BTreeSet<&'a str> {
    let mut libs = BTreeSet::new();
    for module in &config.modules {
        let Some(known) = registry::find_by_name(&registry.modules, &module.name) else {
            continue;
        };
        let features = module
            .crate_features
            .as_deref()
            .unwrap_or(&known.default_features);
        for lib in &known.native_libs {
            if !lib.unless_features.iter().any(|f| features.contains(f)) {
                libs.insert(lib.name.as_str());
            }
        }
    }
    libs
}

/// One platform's config. The module crates' build scripts copy their
/// libraries to `target/native-libs/`, which is where these paths point.
fn native_libs_config(app: AppKind, platform: &str, libs: &BTreeSet<&str>) -> String {
    let source = |file: &str| format!("{}/target/native-libs/{file}", app.crate_dir_to_root());
    let bundle = match platform {
        // Installed into the resource directory: next to the executable on
        // Windows, `/usr/lib/<productName>/` on Linux, which the desktop's
        // build.rs puts on the rpath.
        "windows" | "linux" => {
            let resources: serde_json::Map<String, serde_json::Value> = libs
                .iter()
                .map(|name| {
                    let file = if platform == "windows" {
                        format!("{name}.dll")
                    } else {
                        format!("lib{name}.so")
                    };
                    (source(&file), serde_json::Value::from(file))
                })
                .collect();
            serde_json::json!({ "resources": resources })
        }
        // `Contents/Frameworks/`; tauri-build adds the matching rpath.
        _ => {
            let frameworks: Vec<String> = libs
                .iter()
                .map(|name| source(&format!("lib{name}.dylib")))
                .collect();
            serde_json::json!({ "macOS": { "frameworks": frameworks } })
        }
    };
    let config = serde_json::json!({ "bundle": bundle });
    // Serializing a `Value` cannot fail.
    serde_json::to_string_pretty(&config).unwrap_or_default()
}

/// Ensure the CLI's `main.rs` declares the generated module module.
pub fn ensure_mod_modules(app: AppKind, root: &Path) -> Result<(), String> {
    let main_path = app.main_rs_path(root);
    let content = fs::read_to_string(&main_path)
        .map_err(|e| format!("Failed to read {}: {e}", main_path.display()))?;
    if content.contains("mod modules;") {
        return Ok(());
    }

    let mut lines: Vec<&str> = content.lines().collect();
    let after_use = lines
        .iter()
        .rposition(|line| line.starts_with("use "))
        .map(|i| i + 1)
        .unwrap_or(0);
    lines.insert(after_use, "mod modules;");
    lines.insert(after_use, "");

    fs::write(&main_path, lines.join("\n") + "\n")
        .map_err(|e| format!("Failed to write {}: {e}", main_path.display()))
}

fn source_to_inline_table(app: AppKind, module: &ModuleEntry) -> InlineTable {
    let mut dep = InlineTable::new();
    match &module.source {
        Some(ModuleSource::Workspace) => {
            dep.insert("workspace", Value::from(true));
        }
        // Config paths are workspace-root relative, but this table lands in the
        // app crate's manifest — rebase it like the in-tree override.
        Some(ModuleSource::Path { path }) => {
            dep.insert("path", Value::from(rebase(app, path)));
        }
        // A registry module carries no source: it is the clone under
        // custom_modules/, which validate_paths has already checked for.
        None => {
            dep.insert(
                "path",
                Value::from(rebase(app, &registry::clone_path(&module.name))),
            );
        }
    }
    dep
}

/// Rewrite a workspace-root-relative path so it resolves from the app crate.
fn rebase(app: AppKind, path: &str) -> String {
    normalize_path(&format!("{}/{}", app.crate_dir_to_root(), path))
}

/// Normalize path separators: backslash -> forward slash for Cargo.toml compatibility.
fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Check that every out-of-tree module points at a usable crate.
///
/// Both failures here produce a build that is worse than no build at all — a
/// missing crate, or a clone that drags in a second copy of core — so they stop
/// the run instead of warning.
pub fn validate_paths(config: &BuildConfig, root: &Path) -> Result<(), String> {
    let mut problems = Vec::new();

    for module in &config.modules {
        let path = match &module.source {
            Some(ModuleSource::Workspace) => continue,
            Some(ModuleSource::Path { path }) => path.clone(),
            None => registry::clone_path(&module.name),
        };

        let manifest = root.join(&path).join("Cargo.toml");
        let Ok(manifest) = fs::read_to_string(&manifest) else {
            problems.push(format!(
                "{}: no crate at '{path}' — clone it (see custom_modules/README.md) or drop it \
                 from the selection",
                module.name
            ));
            continue;
        };

        if !core_is_local(&manifest) {
            problems.push(format!(
                "{}: '{path}' still takes modular-agent-core from crates.io. Point it at the \
                 in-tree crate — `modular-agent-core = {{ path = \"../../crates/modular-agent-core\" }}` \
                 — because two linked copies of core mean two `inventory` registries, and the \
                 modules registered in the other one silently disappear.",
                module.name
            ));
        }
    }

    if problems.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Module source problems:\n  - {}",
        problems.join("\n  - ")
    ))
}

/// Whether a crate's `modular-agent-core` dependency resolves inside this
/// workspace (a path, or the workspace entry the clone inherits as a member).
fn core_is_local(manifest: &str) -> bool {
    let Ok(manifest) = manifest.parse::<toml::Table>() else {
        return true; // Let cargo report a malformed manifest.
    };
    let Some(core) = manifest
        .get("dependencies")
        .and_then(|deps| deps.get("modular-agent-core"))
    else {
        return true; // Nothing to double-link.
    };
    core.get("path").is_some() || core.get("workspace").and_then(toml::Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::NativeLib;

    fn registry() -> Registry {
        Registry {
            modules: vec![
                KnownModule {
                    name: "modular-agent-std".into(),
                    description: "Standard modules".into(),
                    in_tree: true,
                    available_features: vec!["test-utils".into()],
                    default_features: vec![],
                    conflicts: vec![],
                    default_for: vec!["desktop".into(), "cli".into()],
                    native_libs: vec![],
                },
                KnownModule {
                    name: "modular-agent-lifelog".into(),
                    description: "Lifelog modules".into(),
                    in_tree: false,
                    available_features: vec![],
                    default_features: vec![],
                    conflicts: vec![],
                    default_for: vec!["desktop".into()],
                    native_libs: vec![],
                },
                KnownModule {
                    name: "modular-agent-example".into(),
                    description: "Example modules".into(),
                    in_tree: false,
                    available_features: vec!["basic".into(), "extra".into()],
                    default_features: vec!["extra".into()],
                    conflicts: vec![],
                    default_for: vec!["desktop".into()],
                    native_libs: vec![NativeLib {
                        name: "example".into(),
                        unless_features: vec!["basic".into()],
                    }],
                },
            ],
        }
    }

    fn entry(
        name: &str,
        source: Option<ModuleSource>,
        features: Option<Vec<String>>,
    ) -> ModuleEntry {
        ModuleEntry {
            name: name.into(),
            source,
            crate_features: features,
        }
    }

    fn scratch(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ma-config-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest_after(label: &str, app: AppKind, config: &BuildConfig) -> String {
        let dir = scratch(label);
        let manifest = app.manifest_path(&dir);
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(
            &manifest,
            "[dependencies]\nserde = \"1\"\nmodular-agent-gone = { git = \"stale\" }\n",
        )
        .unwrap();
        update_manifest(app, config, &registry(), &dir).unwrap();
        let out = fs::read_to_string(&manifest).unwrap();
        let _ = fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn in_tree_modules_become_workspace_dependencies() {
        let config = BuildConfig {
            modules: vec![entry(
                "modular-agent-std",
                Some(ModuleSource::Workspace),
                None,
            )],
        };
        let out = manifest_after("in-tree", AppKind::Desktop, &config);

        assert!(out.contains("modular-agent-std = { workspace = true }"));
        assert!(out.contains(
            "modular-agent-core = { workspace = true, \
             features = [\"mcp-server\", \"workspace\"] }"
        ));
        assert!(out.contains("tauri-plugin-modular-agent = { workspace = true }"));
        assert!(out.contains("modular-agent-javascript = { workspace = true }"));
        // Modules dropped from the selection lose their dependency line.
        assert!(!out.contains("modular-agent-gone"));
    }

    #[test]
    fn in_tree_feature_overrides_spell_out_the_path() {
        let config = BuildConfig {
            modules: vec![entry(
                "modular-agent-std",
                Some(ModuleSource::Workspace),
                Some(vec!["test-utils".into()]),
            )],
        };
        let out = manifest_after("in-tree-features", AppKind::Cli, &config);
        assert!(out.contains("modular-agent-javascript = { workspace = true }"));

        assert!(out.contains(
            "modular-agent-std = { path = \"../../crates/modular-agent-std\", \
             default-features = false, features = [\"test-utils\"] }"
        ));
        // The CLI does not link the Tauri plugin.
        assert!(!out.contains("tauri-plugin-modular-agent"));
    }

    #[test]
    fn unregistered_module_paths_are_rebased_to_the_app_manifest() {
        let config = BuildConfig {
            modules: vec![entry(
                "modular-agent-custom",
                Some(ModuleSource::Path {
                    // Backslashes from a Windows path are normalized for Cargo.
                    path: "custom_modules\\modular-agent-custom".into(),
                }),
                None,
            )],
        };
        let out = manifest_after("custom-path", AppKind::Desktop, &config);

        assert!(out.contains(
            "modular-agent-custom = { path = \"../../../custom_modules/modular-agent-custom\" }"
        ));
    }

    #[test]
    fn registry_modules_resolve_to_their_custom_modules_clone() {
        let config = BuildConfig {
            modules: vec![entry("modular-agent-lifelog", None, None)],
        };
        let out = manifest_after("clone-path", AppKind::Desktop, &config);

        assert!(out.contains(
            "modular-agent-lifelog = { path = \"../../../custom_modules/modular-agent-lifelog\" }"
        ));
        assert!(!out.contains("git ="));
    }

    #[test]
    fn registry_default_features_materialize_for_out_of_tree_deps() {
        let config = BuildConfig {
            modules: vec![entry("modular-agent-example", None, None)],
        };
        let out = manifest_after("registry-defaults", AppKind::Cli, &config);

        assert!(out.contains(
            "modular-agent-example = { path = \"../../custom_modules/modular-agent-example\", \
             default-features = false, features = [\"extra\"] }"
        ));
    }

    fn validate_with_clone(label: &str, core_dep: &str) -> Result<(), String> {
        let dir = scratch(label);
        let crate_dir = dir.join("custom_modules/modular-agent-lifelog");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            format!("[dependencies]\n{core_dep}\n"),
        )
        .unwrap();

        let config = BuildConfig {
            modules: vec![entry("modular-agent-lifelog", None, None)],
        };
        let result = validate_paths(&config, &dir);
        let _ = fs::remove_dir_all(&dir);
        result
    }

    /// The same message has to cover a selection whose registry entry is gone
    /// too: the catalog is now built from the clones, so deleting a clone
    /// deletes its entry.
    #[test]
    fn a_missing_clone_points_at_the_custom_modules_readme() {
        let dir = scratch("missing-clone");
        let config = BuildConfig {
            modules: vec![entry("modular-agent-lifelog", None, None)],
        };
        let err = validate_paths(&config, &dir).unwrap_err();
        let _ = fs::remove_dir_all(&dir);

        assert!(err.contains("no crate at 'custom_modules/modular-agent-lifelog'"));
        assert!(err.contains("custom_modules/README.md"));
    }

    #[test]
    fn a_clone_still_on_the_published_core_is_rejected() {
        let err = validate_with_clone("stale-core", "modular-agent-core = \"0.27.0\"").unwrap_err();
        assert!(err.contains("crates.io"));

        validate_with_clone(
            "path-core",
            "modular-agent-core = { path = \"../../crates/modular-agent-core\" }",
        )
        .unwrap();
    }

    /// Run the native-library generation for the desktop app in a scratch
    /// root, starting from a stale Windows config, and return the three files.
    fn native_libs_configs(label: &str, config: &BuildConfig) -> [Option<String>; 3] {
        let dir = scratch(label);
        let tauri_dir = AppKind::Desktop.tauri_dir(&dir).unwrap();
        fs::create_dir_all(&tauri_dir).unwrap();
        fs::write(tauri_dir.join("tauri.windows.conf.json"), "{}").unwrap();

        generate_native_libs_config(AppKind::Desktop, config, &registry(), &dir).unwrap();
        let files = ["windows", "linux", "macos"]
            .map(|p| fs::read_to_string(tauri_dir.join(format!("tauri.{p}.conf.json"))).ok());
        let _ = fs::remove_dir_all(&dir);
        files
    }

    #[test]
    fn native_libs_of_selected_modules_ship_with_the_installers() {
        let config = BuildConfig {
            modules: vec![
                entry("modular-agent-std", Some(ModuleSource::Workspace), None),
                entry("modular-agent-example", None, None),
            ],
        };
        let [windows, linux, macos] = native_libs_configs("native-libs", &config);
        let json =
            |s: Option<String>| -> serde_json::Value { serde_json::from_str(&s.unwrap()).unwrap() };

        assert_eq!(
            json(windows),
            serde_json::json!({ "bundle": { "resources": {
                "../../../target/native-libs/example.dll": "example.dll"
            } } })
        );
        assert_eq!(
            json(linux),
            serde_json::json!({ "bundle": { "resources": {
                "../../../target/native-libs/libexample.so": "libexample.so"
            } } })
        );
        assert_eq!(
            json(macos),
            serde_json::json!({ "bundle": { "macOS": { "frameworks": [
                "../../../target/native-libs/libexample.dylib"
            ] } } })
        );
    }

    #[test]
    fn a_feature_that_drops_the_library_removes_the_configs() {
        let config = BuildConfig {
            modules: vec![entry(
                "modular-agent-example",
                None,
                Some(vec!["basic".into()]),
            )],
        };
        assert_eq!(
            native_libs_configs("native-libs-dropped", &config),
            [None, None, None]
        );
    }

    #[test]
    fn the_cli_gets_no_tauri_configs() {
        let dir = scratch("native-libs-cli");
        let config = BuildConfig {
            modules: vec![entry("modular-agent-example", None, None)],
        };
        generate_native_libs_config(AppKind::Cli, &config, &registry(), &dir).unwrap();
        let written = fs::read_dir(&dir).unwrap().count();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(written, 0);
    }
}
