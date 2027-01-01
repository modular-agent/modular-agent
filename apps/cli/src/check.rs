//! `ma check`: validate patch files against the modules linked into this build.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use modular_agent_core::{ModularAgent, ModuleSpec, PatchSpec};

#[derive(clap::Args)]
pub(crate) struct CheckArgs {
    /// Patch files, or directories searched recursively for *.json
    #[arg(required = true, value_name = "PATH")]
    paths: Vec<PathBuf>,
}

pub(crate) fn check(args: CheckArgs) -> Result<()> {
    let ma = crate::init_agent()?;

    let mut files = Vec::new();
    for path in &args.paths {
        collect(path, &mut files)?;
    }
    if files.is_empty() {
        bail!("No patch files found");
    }

    let mut failed = 0;
    for file in &files {
        let problems = check_file(file, &ma);
        if !problems.is_empty() {
            failed += 1;
        }
        for problem in problems {
            println!("{}: {problem}", file.display());
        }
    }
    if failed > 0 {
        bail!("{failed} of {} patch(es) have problems", files.len());
    }
    println!("{} patch(es) OK", files.len());
    Ok(())
}

/// Adds `path` itself, or the `*.json` files below it when it is a directory,
/// in name order so the report is stable.
fn collect(path: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if !path.is_dir() {
        files.push(path.to_path_buf());
        return Ok(());
    }
    let mut entries = std::fs::read_dir(path)
        .with_context(|| format!("Failed to read {}", path.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("Failed to read {}", path.display()))?;
    entries.sort();
    for entry in entries {
        if entry.is_dir() || entry.extension().is_some_and(|ext| ext == "json") {
            collect(&entry, files)?;
        }
    }
    Ok(())
}

fn check_file(path: &Path, ma: &ModularAgent) -> Vec<String> {
    let json = match std::fs::read_to_string(path) {
        Ok(json) => json,
        Err(e) => return vec![format!("cannot read: {e}")],
    };
    match PatchSpec::from_json(&json) {
        Ok(spec) => check_spec(spec, ma),
        Err(e) => vec![e.to_string()],
    }
}

/// Validate the same configuration and ports a loaded instance would use.
fn check_spec(spec: PatchSpec, ma: &ModularAgent) -> Vec<String> {
    let mut problems = Vec::new();

    // By id: the module as the runtime builds it, or None when it cannot be
    // built and its ports therefore cannot be checked.
    let mut modules: HashMap<String, Option<ModuleSpec>> = HashMap::new();
    for module in spec.modules {
        let id = module.id.clone();
        if modules.contains_key(&id) {
            problems.push(format!("module {id}: duplicate id"));
            continue;
        }
        if ma.get_module_definition(&module.def_name).is_none() {
            problems.push(format!(
                "module {id}: unknown def_name \"{}\"",
                module.def_name
            ));
            modules.insert(id, None);
            continue;
        }
        let given = module.configs.clone();
        // Built rather than compared with the definition: modules with
        // numbered ports and configs (Switch, Match, ...) generate their own.
        let (built, diagnostic) = match ma.resolve_module(module) {
            Ok(built) => built,
            Err(e) => {
                problems.push(format!("module {id}: {e}"));
                modules.insert(id, None);
                continue;
            }
        };
        if let Some(error) = diagnostic {
            problems.push(format!("module {id} ({}): {error}", built.def_name));
        }
        for key in given.iter().flat_map(|configs| configs.keys()) {
            let kept = built.configs.as_ref().is_some_and(|c| c.contains_key(key));
            // A leading underscore marks a key the runtime already set aside.
            if !kept && !key.starts_with('_') {
                problems.push(format!(
                    "module {id} ({}): unknown config \"{key}\"",
                    built.def_name
                ));
            }
        }
        modules.insert(id, Some(built));
    }

    for c in &spec.connections {
        let wire = format!(
            "connection {}.{} -> {}.{}",
            c.source, c.source_handle, c.target, c.target_handle
        );

        match modules.get(&c.source) {
            None => problems.push(format!("{wire}: no module \"{}\"", c.source)),
            Some(None) => {}
            Some(Some(source)) => {
                let outputs = source.outputs.as_deref().unwrap_or_default();
                if c.source_handle != "err" && !outputs.contains(&c.source_handle) {
                    problems.push(format!(
                        "{wire}: \"{}\" is not an output of {} (outputs: {})",
                        c.source_handle,
                        source.def_name,
                        list(outputs.iter().map(String::as_str).chain(["err"]))
                    ));
                }
            }
        }

        match modules.get(&c.target) {
            None => problems.push(format!("{wire}: no module \"{}\"", c.target)),
            Some(None) => {}
            Some(Some(target)) => {
                let inputs = target.inputs.as_deref().unwrap_or_default();
                let configs = target.configs.as_ref();
                let valid = match c.target_handle.strip_prefix("config:") {
                    Some(key) => configs.is_some_and(|configs| configs.contains_key(key)),
                    None => inputs.contains(&c.target_handle),
                };
                if !valid {
                    let config_handles = configs
                        .into_iter()
                        .flat_map(|configs| configs.keys())
                        .map(|key| format!("config:{key}"))
                        .collect::<Vec<_>>();
                    problems.push(format!(
                        "{wire}: \"{}\" is not an input of {} (inputs: {})",
                        c.target_handle,
                        target.def_name,
                        list(inputs.iter().chain(&config_handles).map(String::as_str))
                    ));
                }
            }
        }
    }

    problems
}

fn list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.collect::<Vec<_>>().join(", ")
}
