//! Resolve one request against a consistent snapshot of the two models.json files.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use modular_agent_core::{CONFIG_DIR_NAME, Error, Result, expand_vars, user_config_dir};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Map, Value};

#[cfg(test)]
mod tests;

pub(crate) type Options = Map<String, Value>;

pub(crate) struct Model {
    pub id: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub options: Options,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsFile {
    #[serde(rename = "$schema")]
    _schema: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    providers: HashMap<String, Provider>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Provider {
    #[serde(rename = "name")]
    _name: Option<String>,
    base_url: Option<String>,
    api: Option<Api>,
    api_key: Option<String>,
    #[serde(default)]
    options: Options,
    #[serde(default)]
    models: Vec<ModelEntry>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum Api {
    OpenaiCompletions,
    AnthropicMessages,
}

// Old capability and pricing fields are metadata, never request parameters.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelEntry {
    id: String,
    #[serde(default)]
    options: Options,
    #[serde(rename = "name")]
    _name: Option<String>,
    #[serde(rename = "reasoning")]
    _reasoning: Option<bool>,
    #[serde(rename = "thinkingLevelMap")]
    _thinking_level_map: Option<HashMap<String, Option<String>>>,
    #[serde(rename = "input")]
    _input: Option<Vec<String>>,
    #[serde(rename = "contextWindow")]
    _context_window: Option<u32>,
    #[serde(rename = "maxTokens")]
    _max_tokens: Option<u32>,
    #[serde(rename = "cost")]
    _cost: Option<Map<String, Value>>,
}

pub(crate) fn validate_options(options: &Options) -> Result<(), String> {
    for key in ["model", "messages", "stream"] {
        if options.contains_key(key) {
            return Err(format!("Reserved key in options: {key}"));
        }
    }
    Ok(())
}

impl ModelsFile {
    fn parse(source: &str) -> Result<Self, String> {
        // serde's error text can include a value from the file, including a key.
        let file: Self = serde_json::from_str(&strip_jsonc(source)).map_err(|e| {
            format!(
                "Invalid settings at line {}, column {}",
                e.line(),
                e.column()
            )
        })?;
        for (id, provider) in &file.providers {
            if id.trim().is_empty() || id.contains('/') {
                return Err("Expected a provider ID without '/'".into());
            }
            if matches!(id.as_str(), "openai" | "claude") {
                if provider.api.is_some() {
                    return Err(format!("Built-in provider '{id}' cannot override api"));
                }
            } else if provider.api.is_none() || provider.base_url.is_none() {
                return Err(format!("Provider '{id}' needs api and baseUrl"));
            }
            validate_options(&provider.options)?;
            let mut ids = HashSet::new();
            for model in &provider.models {
                if model.id.trim().is_empty() || !ids.insert(&model.id) {
                    return Err(format!("Empty or duplicate model ID in '{id}'"));
                }
                validate_options(&model.options)?;
            }
        }
        Ok(file)
    }
}

impl Provider {
    fn resolve(
        &self,
        provider: &str,
        id: &str,
        lookup: &impl Fn(&str) -> Option<String>,
    ) -> Result<Model> {
        if provider == "claude" || matches!(self.api, Some(Api::AnthropicMessages)) {
            return Err(Error::InvalidConfig(format!(
                "Provider '{provider}' does not use Chat Completions"
            )));
        }
        let api_key = self
            .api_key
            .as_deref()
            .map(|raw| expand_vars(raw, lookup))
            .transpose()
            .map_err(|var| {
                Error::InvalidConfig(format!(
                    "Undefined environment variable {var} in '{provider}' apiKey"
                ))
            })?
            .filter(|s| !s.is_empty());
        let mut options = self.options.clone();
        if let Some(entry) = self.models.iter().find(|entry| entry.id == id) {
            options.extend(entry.options.clone());
        }
        Ok(Model {
            id: id.to_owned(),
            base_url: self
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            api_key,
            options,
        })
    }
}

// Compare the actual bytes, including on filesystems with coarse timestamps.
// Keep invalid revisions as errors until the file changes, never as stale credentials.
struct CachedFile {
    source: String,
    parsed: Result<ModelsFile, String>,
}

#[derive(Default)]
struct Models {
    user: Option<CachedFile>,
    workspace: Option<CachedFile>,
}

fn refresh(slot: &mut Option<CachedFile>, path: &Path) -> Result<()> {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            *slot = None;
            return Ok(());
        }
        Err(e) => {
            return Err(Error::InvalidConfig(format!(
                "Cannot read {}: {e}",
                path.display()
            )));
        }
    };
    if slot.as_ref().is_none_or(|file| file.source != source) {
        *slot = Some(CachedFile {
            parsed: ModelsFile::parse(&source),
            source,
        });
    }
    Ok(())
}

impl Models {
    fn resolve(
        &mut self,
        user: Option<&Path>,
        workspace: &Path,
        selector: &str,
        lookup: &impl Fn(&str) -> Option<String>,
    ) -> Result<Model> {
        let (name, id) = selector
            .split_once('/')
            .filter(|(name, id)| !name.trim().is_empty() && !id.trim().is_empty())
            .ok_or_else(|| {
                Error::InvalidConfig("Expected model in provider/model format".into())
            })?;

        let mut selected = None;
        for (slot, path) in [
            (&mut self.user, user.filter(|p| *p != workspace)),
            (&mut self.workspace, Some(workspace)),
        ] {
            let Some(path) = path else { continue };
            refresh(slot, path)?;
            if let Some(file) = slot {
                let parsed = file
                    .parsed
                    .as_ref()
                    .map_err(|e| Error::InvalidConfig(format!("{}: {e}", path.display())))?;
                if let Some(provider) = parsed.providers.get(name) {
                    selected = Some(provider);
                }
            }
        }
        match selected {
            Some(provider) => provider.resolve(name, id, lookup),
            None if matches!(name, "openai" | "claude") => {
                Provider::default().resolve(name, id, lookup)
            }
            None => Err(Error::InvalidConfig(format!("Unknown provider '{name}'"))),
        }
    }
}

pub(crate) async fn resolve(selector: String) -> Result<Model> {
    static MODELS: std::sync::LazyLock<Mutex<Models>> = std::sync::LazyLock::new(Mutex::default);
    tokio::task::spawn_blocking(move || {
        let user = user_config_dir().map(|dir| dir.join("models.json"));
        let workspace = std::path::absolute(PathBuf::from(CONFIG_DIR_NAME).join("models.json"))
            .map_err(|e| Error::IoError(e.to_string()))?;
        MODELS
            .lock()
            .resolve(user.as_deref(), &workspace, &selector, &|var| {
                std::env::var(var).ok()
            })
    })
    .await
    .map_err(|_| Error::IoError("Could not load models.json".into()))?
}

/// Turns JSONC into JSON by blanking out `//` and `/* */` comments and
/// trailing commas, so a template can keep entries commented out. Every
/// byte is replaced in place (newlines kept), so serde_json's line and
/// column still point into the file as written.
fn strip_jsonc(text: &str) -> String {
    let src = text.as_bytes();
    let mut out = src.to_vec();
    let mut in_string = false;
    // A comma that turns out to be trailing if `}` or `]` comes next.
    let mut can_end_value = false;
    let mut pending_comma = None;
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        if in_string {
            match c {
                b'\\' => i += 1,
                b'"' => {
                    in_string = false;
                    can_end_value = true;
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        match (c, src.get(i + 1)) {
            (b'/', Some(b'/')) => {
                while i < src.len() && src[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            (b'/', Some(b'*')) => {
                let start = i;
                i += 2;
                while i < src.len() && !(src[i] == b'*' && src.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                if i == src.len() {
                    // Leave the slash visible so serde reports the unclosed comment.
                    break;
                }
                i += 2;
                for byte in &mut out[start..i] {
                    if !matches!(*byte, b'\n' | b'\r') {
                        *byte = b' ';
                    }
                }
                continue;
            }
            (b',', _) => {
                pending_comma = can_end_value.then_some(i);
                can_end_value = false;
            }
            (b'}' | b']', _) => {
                can_end_value = true;
                if let Some(comma) = pending_comma.take() {
                    out[comma] = b' ';
                }
            }
            (b'"', _) => {
                in_string = true;
                pending_comma = None;
            }
            _ if c.is_ascii_whitespace() => {}
            _ => {
                pending_comma = None;
                can_end_value = !matches!(c, b'[' | b'{' | b':');
            }
        }
        i += 1;
    }
    // Only whole comments (all their bytes) and ASCII commas were replaced,
    // so the result is still valid UTF-8.
    String::from_utf8(out).expect("blanking whole comments preserves UTF-8")
}
