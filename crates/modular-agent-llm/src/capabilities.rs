//! Model capability registry.
//!
//! Resolves per-model metadata (context window, max output tokens, thinking
//! levels, cost rates, image input) from three layers, highest priority first:
//!
//! 1. The model's entry in `models.json` (see `models_config.rs`),
//!    matched by exact ID within the provider the model string names
//! 2. Built-in static table (major official Claude / OpenAI models), for the
//!    built-in `claude` / `openai` providers only
//! 3. Conservative defaults (8192 tokens)
//!
//! The built-in table matches by longest prefix, so snapshot suffixes
//! (`claude-sonnet-4-6-20260115`) and `-latest` aliases resolve to their base
//! entry. A `models.json` entry overrides only the fields it sets.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::models_config::UserModel;
use crate::provider::{ModelIdentifier, ProviderKind};

/// Reasoning intensity vocabulary shared across providers, in increasing
/// order (Pi's vocabulary minus "off").
///
/// "off" is represented as the *absence* of a level (`Option<ThinkingLevel>`
/// on the consumer side), not as a variant, so that
/// [`ModelCapabilities::thinking_levels`] only lists levels a model supports.
/// Consumed by the `thinking_level` module configuration and as the keys of
/// `thinkingLevelMap` in `models.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ThinkingLevel {
    /// Parse the `thinking_level` config value. "off" and anything
    /// unrecognized both map to `None` so a typo degrades to no thinking
    /// instead of an error mid-flow.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Ordinal used for nearest-level clamping.
    fn rank(self) -> i32 {
        self as i32
    }
}

/// Clamp a requested thinking level to the nearest level the model supports,
/// returning that level's registry entry (level + provider-side parameter).
///
/// `None` requested means "off" and always yields `None`. An empty
/// `supported` list (model without thinking support) silently yields `None`
/// as well, so patches can set a thinking level once and still work on
/// non-reasoning models. Ties between an equally-distant lower and higher
/// level resolve to the lower (cheaper) one.
pub(crate) fn clamp_thinking_level(
    requested: Option<ThinkingLevel>,
    supported: &[(ThinkingLevel, Option<String>)],
) -> Option<(ThinkingLevel, Option<String>)> {
    let requested = requested?;
    supported
        .iter()
        .min_by_key(|(level, _)| {
            let distance = (level.rank() - requested.rank()).abs();
            // Secondary key makes the lower level win an equal distance.
            (distance, level.rank())
        })
        .cloned()
}

/// API cost rates in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ModelCostRates {
    pub input: f64,
    pub output: f64,
    /// Rate for input tokens read from the prompt cache. `None` means the
    /// cached rate is unknown; cost consumers fall back to `input`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// Rate for input tokens written to the prompt cache. `None` means the
    /// provider has no separate write billing (or it is unknown); cost
    /// consumers fall back to `input`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// Fully resolved capabilities for one model. Every field has a value;
/// unknown models fall back to conservative defaults.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelCapabilities {
    /// Total context window in tokens (input + output).
    pub context_window: u32,
    /// Maximum output tokens per request.
    pub max_tokens: u32,
    /// Whether the model supports extended thinking / reasoning.
    pub reasoning: bool,
    /// Supported thinking levels. The `Option<String>` is the provider-side
    /// parameter value for that level (OpenAI `reasoning_effort`, Claude
    /// adaptive `effort`); `None` means there is no per-level parameter and
    /// the caller maps the level to the provider mechanism itself (Claude
    /// `budget_tokens` amounts).
    /// Empty means thinking is unsupported.
    pub thinking_levels: Vec<(ThinkingLevel, Option<String>)>,
    /// Cost rates in USD per Mtok; `None` when unknown.
    pub cost: Option<ModelCostRates>,
    /// Whether the model accepts image input.
    pub image_input: bool,
}

/// Capabilities merged across the registry layers, with `None` for fields no
/// layer knows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCapabilitiesEntry {
    pub context_window: Option<u32>,
    pub max_tokens: Option<u32>,
    pub thinking_levels: Option<Vec<(ThinkingLevel, Option<String>)>>,
    pub cost: Option<ModelCostRates>,
    pub image_input: Option<bool>,
}

impl ModelCapabilitiesEntry {
    /// Overwrite self with the `Some` fields of `other`. `thinking_levels`
    /// and `cost` are replaced wholesale, not element-merged.
    fn overwrite_with(&mut self, other: &Self) {
        if other.context_window.is_some() {
            self.context_window = other.context_window;
        }
        if other.max_tokens.is_some() {
            self.max_tokens = other.max_tokens;
        }
        if other.thinking_levels.is_some() {
            self.thinking_levels = other.thinking_levels.clone();
        }
        if other.cost.is_some() {
            self.cost = other.cost;
        }
        if other.image_input.is_some() {
            self.image_input = other.image_input;
        }
    }

    /// Apply a `models.json` entry: scalar fields overwrite, `reasoning`
    /// toggles the provider's default levels, and `thinkingLevelMap` edits
    /// the resulting level list one level at a time.
    fn apply_user_model(&mut self, user: &UserModel, kind: ProviderKind) {
        self.overwrite_with(&ModelCapabilitiesEntry {
            context_window: user.context_window,
            max_tokens: user.max_tokens,
            thinking_levels: None,
            cost: user.cost,
            image_input: user.image_input,
        });

        match user.reasoning {
            Some(false) => self.thinking_levels = Some(vec![]),
            Some(true) if self.thinking_levels.as_ref().is_none_or(|l| l.is_empty()) => {
                self.thinking_levels = Some(default_thinking_levels(kind));
            }
            _ => {}
        }

        if let Some(map) = &user.thinking_level_map {
            let mut levels = self.thinking_levels.take().unwrap_or_default();
            for (level, param) in map {
                levels.retain(|(l, _)| l != level);
                if let Some(param) = param {
                    levels.push((*level, Some(param.clone())));
                }
            }
            levels.sort_by_key(|(level, _)| *level);
            self.thinking_levels = Some(levels);
        }
    }

    fn into_capabilities(self) -> ModelCapabilities {
        let thinking_levels = self.thinking_levels.unwrap_or_default();
        ModelCapabilities {
            context_window: self.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            max_tokens: self.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            reasoning: !thinking_levels.is_empty(),
            thinking_levels,
            cost: self.cost,
            image_input: self.image_input.unwrap_or(false),
        }
    }
}

impl ModelCapabilities {
    fn to_entry(&self) -> ModelCapabilitiesEntry {
        ModelCapabilitiesEntry {
            context_window: Some(self.context_window),
            max_tokens: Some(self.max_tokens),
            thinking_levels: Some(self.thinking_levels.clone()),
            cost: self.cost,
            image_input: Some(self.image_input),
        }
    }
}

// Conservative defaults preserving pre-registry behavior (the historical
// 8192-token Claude hardcode).
pub(crate) const DEFAULT_MAX_TOKENS: u32 = 8192;
pub(crate) const DEFAULT_CONTEXT_WINDOW: u32 = 8192;

/// Levels a model gets from `reasoning: true` when no other layer lists any:
/// minimal through high, as in Pi (xhigh and max only when mapped
/// explicitly). OpenAI takes the level name as `reasoning_effort`; Claude
/// (budget_tokens amounts) has no per-level parameter.
fn default_thinking_levels(kind: ProviderKind) -> Vec<(ThinkingLevel, Option<String>)> {
    use ThinkingLevel::*;
    [Minimal, Low, Medium, High]
        .into_iter()
        .map(|level| {
            let param = (kind == ProviderKind::OpenAI).then(|| level.as_str().to_string());
            (level, param)
        })
        .collect()
}

// ============================================================================
// Built-in static table
// ============================================================================

struct BuiltinModel {
    provider: ProviderKind,
    prefix: &'static str,
    caps: ModelCapabilities,
}

/// All built-in models accept image input and derive `reasoning` from the
/// thinking-level list, which happens to hold for the current catalog.
fn builtin(
    provider: ProviderKind,
    prefix: &'static str,
    context_window: u32,
    max_tokens: u32,
    thinking_levels: Vec<(ThinkingLevel, Option<String>)>,
    cost: ModelCostRates,
) -> BuiltinModel {
    BuiltinModel {
        provider,
        prefix,
        caps: ModelCapabilities {
            context_window,
            max_tokens,
            reasoning: !thinking_levels.is_empty(),
            thinking_levels,
            cost: Some(cost),
            image_input: true,
        },
    }
}

/// Anthropic's published cache multipliers apply uniformly across current
/// Claude models: reads are 0.1x input, 5-minute cache writes are 1.25x.
///
/// The write rate assumes the 5-minute TTL. 1-hour cache writes (ChatModule
/// `cache_retention = "long"`) are billed at 2x, but Anthropic reports one
/// combined cache-write token count, so the rate cannot be picked per write;
/// users on 1h retention can override `cacheWrite` via models.json.
fn claude_cost(input: f64, output: f64) -> ModelCostRates {
    ModelCostRates {
        input,
        output,
        cache_read: Some(input * 0.1),
        cache_write: Some(input * 1.25),
    }
}

/// OpenAI gpt-5 family: published cached-input rate is 0.1x input; cache
/// writes are not billed separately, so `cache_write` stays `None`.
fn openai_gpt5_cost(input: f64, output: f64) -> ModelCostRates {
    ModelCostRates {
        input,
        output,
        cache_read: Some(input * 0.1),
        cache_write: None,
    }
}

/// Cost with no known cache rates (older OpenAI models: cached-input
/// multipliers vary per model, so they are left for models.json overrides).
fn plain_cost(input: f64, output: f64) -> ModelCostRates {
    ModelCostRates {
        input,
        output,
        cache_read: None,
        cache_write: None,
    }
}

/// Claude adaptive thinking with effort levels. `Minimal` is absent because
/// Claude's effort vocabulary starts at low. `xhigh` arrived with Opus 4.7,
/// so Opus 4.6 / Sonnet 4.6 go from high straight to max. `budget_tokens`
/// does not apply here: it is rejected or deprecated on adaptive-thinking
/// models. The effort string reaches the API as `output_config.effort`
/// alongside `thinking: {"type": "adaptive"}`.
fn adaptive_levels(xhigh: bool) -> Vec<(ThinkingLevel, Option<String>)> {
    use ThinkingLevel::*;
    let mut levels = vec![Low, Medium, High];
    if xhigh {
        levels.push(XHigh);
    }
    levels.push(Max);
    levels
        .into_iter()
        .map(|level| (level, Some(level.as_str().to_string())))
        .collect()
}

/// OpenAI `reasoning_effort` levels. gpt-5.1 dropped "minimal" in favor of
/// "none", so the parameter value for `Minimal` varies per model.
fn openai_effort_levels(minimal_param: &str) -> Vec<(ThinkingLevel, Option<String>)> {
    use ThinkingLevel::*;
    vec![
        (Minimal, Some(minimal_param.into())),
        (Low, Some("low".into())),
        (Medium, Some("medium".into())),
        (High, Some("high".into())),
    ]
}

fn openai_gpt6_effort_levels(supports_none: bool) -> Vec<(ThinkingLevel, Option<String>)> {
    let mut levels = openai_effort_levels("none");
    if !supports_none {
        levels.retain(|(level, _)| *level != ThinkingLevel::Minimal);
    }
    levels.extend([
        (ThinkingLevel::XHigh, Some("xhigh".into())),
        (ThinkingLevel::Max, Some("max".into())),
    ]);
    levels
}

// Data sources:
// - GPT-6 Luna / GPT-6.1 Terra / GPT-6.2 Astra and Sol:
//   https://developers.openai.com/api/docs/models/gpt-6-luna
//   https://developers.openai.com/api/docs/models/gpt-6.1-terra
//   https://developers.openai.com/api/docs/models/gpt-6.2-astra
//   https://developers.openai.com/api/docs/models/gpt-6.2-sol
//   Checked 2026-12-06. Standard short-context pricing; Terra/Astra/Sol
//   cache writes use 30-minute retention. Long-context and
//   service-tier multipliers are not represented by this static registry.
// - Current Claude models: claude-api skill catalog (cached 2026-06-04;
//   effort levels re-checked 2026-11-14).
// - Legacy Claude entries (claude-sonnet-4-5, claude-opus-4-5) and ALL
//   older OpenAI entries: author knowledge as of 2026-01. These are reasonable
//   defaults meant to be corrected via models.json if they drift.
// Prefixes must be unique within a provider; longest prefix wins, so e.g.
// `gpt-5-mini` shadows `gpt-5` for `gpt-5-mini-*` names. `gpt-5` also
// matches `gpt-5-chat-latest` (non-reasoning); accepted as an overridable
// default.
static BUILTIN_MODELS: LazyLock<Vec<BuiltinModel>> = LazyLock::new(|| {
    use ProviderKind::{Claude, OpenAI};
    vec![
        // Claude
        builtin(
            Claude,
            "claude-fable-5",
            1_000_000,
            128_000,
            adaptive_levels(true),
            claude_cost(10.0, 50.0),
        ),
        builtin(
            Claude,
            "claude-opus-4-8",
            1_000_000,
            128_000,
            adaptive_levels(true),
            claude_cost(5.0, 25.0),
        ),
        builtin(
            Claude,
            "claude-opus-4-7",
            1_000_000,
            128_000,
            adaptive_levels(true),
            claude_cost(5.0, 25.0),
        ),
        builtin(
            Claude,
            "claude-opus-4-6",
            1_000_000,
            128_000,
            adaptive_levels(false),
            claude_cost(5.0, 25.0),
        ),
        builtin(
            Claude,
            "claude-sonnet-4-6",
            1_000_000,
            64_000,
            adaptive_levels(false),
            claude_cost(3.0, 15.0),
        ),
        builtin(
            Claude,
            "claude-haiku-4-5",
            200_000,
            64_000,
            default_thinking_levels(Claude),
            claude_cost(1.0, 5.0),
        ),
        builtin(
            Claude,
            "claude-sonnet-4-5",
            200_000,
            64_000,
            default_thinking_levels(Claude),
            claude_cost(3.0, 15.0),
        ),
        builtin(
            Claude,
            "claude-opus-4-5",
            200_000,
            64_000,
            default_thinking_levels(Claude),
            claude_cost(5.0, 25.0),
        ),
        // OpenAI
        builtin(
            OpenAI,
            "gpt-6.2-astra",
            1_050_000,
            128_000,
            openai_gpt6_effort_levels(false),
            ModelCostRates {
                input: 8.0,
                output: 40.0,
                cache_read: Some(0.4),
                cache_write: Some(10.0),
            },
        ),
        builtin(
            OpenAI,
            "gpt-6.2-sol",
            1_050_000,
            128_000,
            openai_gpt6_effort_levels(false),
            ModelCostRates {
                input: 2.0,
                output: 10.0,
                cache_read: Some(0.1),
                cache_write: Some(2.5),
            },
        ),
        builtin(
            OpenAI,
            "gpt-6-luna",
            1_050_000,
            128_000,
            openai_gpt6_effort_levels(true),
            ModelCostRates {
                input: 0.1,
                output: 0.5,
                cache_read: Some(0.01),
                cache_write: Some(0.125),
            },
        ),
        builtin(
            OpenAI,
            "gpt-6.1-terra",
            1_050_000,
            128_000,
            openai_gpt6_effort_levels(true),
            ModelCostRates {
                input: 1.0,
                output: 5.0,
                cache_read: Some(0.05),
                cache_write: Some(1.25),
            },
        ),
        builtin(
            OpenAI,
            "gpt-5.1",
            400_000,
            128_000,
            openai_effort_levels("none"),
            openai_gpt5_cost(1.25, 10.0),
        ),
        builtin(
            OpenAI,
            "gpt-5-mini",
            400_000,
            128_000,
            openai_effort_levels("minimal"),
            openai_gpt5_cost(0.25, 2.0),
        ),
        builtin(
            OpenAI,
            "gpt-5-nano",
            400_000,
            128_000,
            openai_effort_levels("minimal"),
            openai_gpt5_cost(0.05, 0.40),
        ),
        builtin(
            OpenAI,
            "gpt-5",
            400_000,
            128_000,
            openai_effort_levels("minimal"),
            openai_gpt5_cost(1.25, 10.0),
        ),
        builtin(
            OpenAI,
            "gpt-4.1-mini",
            1_047_576,
            32_768,
            vec![],
            plain_cost(0.40, 1.60),
        ),
        builtin(
            OpenAI,
            "gpt-4.1-nano",
            1_047_576,
            32_768,
            vec![],
            plain_cost(0.10, 0.40),
        ),
        builtin(
            OpenAI,
            "gpt-4.1",
            1_047_576,
            32_768,
            vec![],
            plain_cost(2.0, 8.0),
        ),
        builtin(
            OpenAI,
            "gpt-4o-mini",
            128_000,
            16_384,
            vec![],
            plain_cost(0.15, 0.60),
        ),
        builtin(
            OpenAI,
            "gpt-4o",
            128_000,
            16_384,
            vec![],
            plain_cost(2.50, 10.0),
        ),
    ]
});

// ============================================================================
// Resolution
// ============================================================================

/// Longest-prefix match over `(prefix, value)` candidates. Case-sensitive,
/// no normalization. The empty prefix matches every model name.
fn longest_prefix_match<'a, T>(
    model_name: &str,
    candidates: impl Iterator<Item = (&'a str, &'a T)>,
) -> Option<&'a T> {
    let mut best: Option<(&str, &T)> = None;
    for (prefix, value) in candidates {
        if model_name.starts_with(prefix) && best.is_none_or(|(bp, _)| prefix.len() > bp.len()) {
            best = Some((prefix, value));
        }
    }
    best.map(|(_, v)| v)
}

/// Merged (models.json > static) entry with `None` for unknown fields.
/// Request-building code uses this to distinguish "known limit" from
/// "unknown model" (only known models get clamped).
pub(crate) fn resolve_entry(id: &ModelIdentifier) -> ModelCapabilitiesEntry {
    let mut merged = ModelCapabilitiesEntry::default();

    // Layer 2: built-in static table — official endpoints only, longest
    // prefix wins.
    if id.config.builtin
        && let Some(caps) = longest_prefix_match(
            &id.model_name,
            BUILTIN_MODELS
                .iter()
                .filter(|m| m.provider == id.provider)
                .map(|m| (m.prefix, &m.caps)),
        )
    {
        merged.overwrite_with(&caps.to_entry());
    }

    // Layer 1: models.json — exact model ID within this provider.
    if let Some(user) = id.config.models.get(&id.model_name) {
        merged.apply_user_model(user, id.provider);
    }

    merged
}

/// Resolve full capabilities for a model, falling back to defaults for any
/// field no layer knows about. Synchronous and cheap; safe to call per turn.
pub fn lookup_capabilities(id: &ModelIdentifier) -> ModelCapabilities {
    resolve_entry(id).into_capabilities()
}

/// Clamp a user-configured max_tokens to a model limit.
/// `configured <= 0` means "unset" and returns `None` (caller decides the
/// provider-specific default). Values above `u32::MAX` saturate.
/// `limit == None` (unknown model) leaves the configured value untouched so
/// users running local models they know better than the registry aren't
/// clamped down to a guessed default.
pub(crate) fn clamp_max_tokens(configured: i64, limit: Option<u32>) -> Option<u32> {
    if configured <= 0 {
        return None;
    }
    let v = u32::try_from(configured).unwrap_or(u32::MAX);
    Some(match limit {
        Some(l) => v.min(l),
        None => v,
    })
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models_config::test_support::config_from_json;

    /// A model string resolved against the built-in providers only.
    fn id(provider: ProviderKind, name: &str) -> ModelIdentifier {
        let prefix = match provider {
            ProviderKind::OpenAI => "openai",
            ProviderKind::Claude => "claude",
        };
        with_json("{}", &format!("{prefix}/{name}"))
    }

    /// A model string resolved against the given `models.json` text. Built
    /// directly rather than through `parse`, whose provider-feature check
    /// would fail these tests in reduced-feature builds.
    fn with_json(json: &str, model: &str) -> ModelIdentifier {
        let config = config_from_json(json);
        let (provider_id, model_name) = model.split_once('/').expect("provider/model");
        let provider = config
            .provider(provider_id)
            .expect("known provider")
            .clone();
        ModelIdentifier {
            provider: provider.kind,
            model_name: model_name.to_string(),
            config: provider,
        }
    }

    // -- prefix matching over the built-in table --

    #[test]
    fn current_openai_models_have_full_capabilities() {
        for (name, input, output, cache_read, cache_write, supports_none) in [
            ("gpt-6-luna", 0.1, 0.5, 0.01, 0.125, true),
            ("gpt-6.1-terra", 1.0, 5.0, 0.05, 1.25, true),
            ("gpt-6.2-astra", 8.0, 40.0, 0.4, 10.0, false),
            ("gpt-6.2-sol", 2.0, 10.0, 0.1, 2.5, false),
        ] {
            let caps = lookup_capabilities(&id(ProviderKind::OpenAI, name));
            assert_eq!(caps.context_window, 1_050_000);
            assert_eq!(caps.max_tokens, 128_000);
            assert!(caps.image_input);
            assert!(caps.reasoning);
            assert_eq!(
                caps.cost,
                Some(ModelCostRates {
                    input,
                    output,
                    cache_read: Some(cache_read),
                    cache_write: Some(cache_write),
                })
            );
            let mut expected = vec![
                (ThinkingLevel::Low, Some("low".into())),
                (ThinkingLevel::Medium, Some("medium".into())),
                (ThinkingLevel::High, Some("high".into())),
                (ThinkingLevel::XHigh, Some("xhigh".into())),
                (ThinkingLevel::Max, Some("max".into())),
            ];
            if supports_none {
                expected.insert(0, (ThinkingLevel::Minimal, Some("none".into())));
            }
            assert_eq!(caps.thinking_levels, expected);
            assert_eq!(
                clamp_thinking_level(Some(ThinkingLevel::Minimal), &caps.thinking_levels),
                Some(expected[0].clone()),
            );
        }
    }

    #[test]
    fn prefix_match_exact() {
        let caps = lookup_capabilities(&id(ProviderKind::Claude, "claude-sonnet-4-6"));
        assert_eq!(caps.context_window, 1_000_000);
        assert_eq!(caps.max_tokens, 64_000);
        assert!(caps.reasoning);
        assert!(caps.image_input);
    }

    #[test]
    fn prefix_match_snapshot_suffix() {
        let caps = lookup_capabilities(&id(ProviderKind::Claude, "claude-sonnet-4-6-20260115"));
        assert_eq!(caps.context_window, 1_000_000);
        assert_eq!(caps.max_tokens, 64_000);

        let caps = lookup_capabilities(&id(ProviderKind::OpenAI, "gpt-5-2025-08-07"));
        assert_eq!(caps.context_window, 400_000);
        assert_eq!(caps.max_tokens, 128_000);
        assert!(caps.reasoning);
    }

    #[test]
    fn prefix_match_longest_wins() {
        let caps = lookup_capabilities(&id(ProviderKind::OpenAI, "gpt-5-mini-xxx"));
        assert_eq!(
            caps.cost,
            Some(ModelCostRates {
                input: 0.25,
                output: 2.0,
                cache_read: Some(0.025),
                cache_write: None,
            })
        );

        let caps = lookup_capabilities(&id(ProviderKind::OpenAI, "gpt-5.1"));
        // gpt-5.1 uses "none" for minimal effort, distinguishing it from gpt-5.
        assert_eq!(
            caps.thinking_levels[0],
            (ThinkingLevel::Minimal, Some("none".to_string()))
        );
    }

    #[test]
    fn builtin_cache_rates() {
        // Claude: reads 0.1x input, writes 1.25x input. Compare via the same
        // float expressions the table uses (3.0 * 0.1 is not exactly 0.3).
        let caps = lookup_capabilities(&id(ProviderKind::Claude, "claude-sonnet-4-6"));
        assert_eq!(
            caps.cost,
            Some(ModelCostRates {
                input: 3.0,
                output: 15.0,
                cache_read: Some(3.0 * 0.1),
                cache_write: Some(3.0 * 1.25),
            })
        );

        // OpenAI gpt-5 family: cached reads 0.1x input, no write billing.
        let caps = lookup_capabilities(&id(ProviderKind::OpenAI, "gpt-5"));
        assert_eq!(
            caps.cost,
            Some(ModelCostRates {
                input: 1.25,
                output: 10.0,
                cache_read: Some(0.125),
                cache_write: None,
            })
        );

        // Older OpenAI models: cached rates unknown.
        let caps = lookup_capabilities(&id(ProviderKind::OpenAI, "gpt-4o"));
        let cost = caps.cost.expect("gpt-4o has cost");
        assert_eq!(cost.cache_read, None);
        assert_eq!(cost.cache_write, None);
    }

    #[test]
    fn builtin_claude_effort_levels() {
        let levels = |name: &str| {
            lookup_capabilities(&id(ProviderKind::Claude, name))
                .thinking_levels
                .into_iter()
                .map(|(level, _)| level)
                .collect::<Vec<_>>()
        };
        use ThinkingLevel::*;
        assert_eq!(
            levels("claude-opus-4-8"),
            vec![Low, Medium, High, XHigh, Max]
        );
        assert_eq!(levels("claude-sonnet-4-6"), vec![Low, Medium, High, Max]);
        assert_eq!(levels("claude-haiku-4-5"), vec![Minimal, Low, Medium, High]);
    }

    #[test]
    fn prefix_match_provider_scoped() {
        let caps = lookup_capabilities(&id(ProviderKind::Claude, "gpt-5"));
        assert_eq!(caps.context_window, DEFAULT_CONTEXT_WINDOW);
        assert_eq!(caps.max_tokens, DEFAULT_MAX_TOKENS);
        assert!(!caps.reasoning);
    }

    #[test]
    fn builtin_table_skips_custom_providers() {
        // A proxy speaking the OpenAI API is not OpenAI: its gpt-5 may have
        // different limits and prices.
        let caps = lookup_capabilities(&with_json(
            r#"{ "providers": { "proxy": { "baseUrl": "http://h", "api": "openai-completions" } } }"#,
            "proxy/gpt-5",
        ));
        assert_eq!(caps.context_window, DEFAULT_CONTEXT_WINDOW);
        assert_eq!(caps.cost, None);
    }

    #[test]
    fn unknown_model_falls_back_to_default() {
        let caps = lookup_capabilities(&id(ProviderKind::OpenAI, "totally-unknown"));
        assert_eq!(caps.context_window, 8192);
        assert_eq!(caps.max_tokens, 8192);
        assert!(!caps.reasoning);
        assert!(caps.thinking_levels.is_empty());
        assert_eq!(caps.cost, None);
        assert!(!caps.image_input);
    }

    // -- models.json entries --

    #[test]
    fn user_entry_overrides_builtin_fields() {
        let json = r#"{ "providers": { "claude": { "models": [
            { "id": "claude-sonnet-4-6", "cost": { "input": 9.9, "output": 99.9 } }
        ] } } }"#;
        let caps = lookup_capabilities(&with_json(json, "claude/claude-sonnet-4-6"));
        assert_eq!(
            caps.cost,
            Some(ModelCostRates {
                input: 9.9,
                output: 99.9,
                cache_read: None,
                cache_write: None,
            })
        );
        // Non-overridden fields keep their built-in values.
        assert_eq!(caps.context_window, 1_000_000);
        assert_eq!(caps.max_tokens, 64_000);

        // Exact match only: a snapshot of the same model keeps the built-in
        // cost.
        let caps = lookup_capabilities(&with_json(json, "claude/claude-sonnet-4-6-20260115"));
        assert_eq!(caps.cost.map(|c| c.input), Some(3.0));
    }

    #[test]
    fn user_entry_is_scoped_to_its_provider() {
        let json = r#"{ "providers": {
            "claude": { "models": [{ "id": "shared-name", "contextWindow": 1000 }] },
            "lm": { "baseUrl": "http://h", "api": "anthropic-messages" }
        } }"#;
        let caps = lookup_capabilities(&with_json(json, "lm/shared-name"));
        assert_eq!(caps.context_window, DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn user_entry_for_custom_provider_model() {
        let caps = lookup_capabilities(&with_json(
            r#"{ "providers": { "lm": {
                "baseUrl": "http://h", "api": "openai-completions",
                "models": [{
                    "id": "local-model", "contextWindow": 32768, "maxTokens": 4096,
                    "input": ["text", "image"], "cost": { "input": 0, "output": 0 }
                }]
            } } }"#,
            "lm/local-model",
        ));
        assert_eq!(caps.context_window, 32768);
        assert_eq!(caps.max_tokens, 4096);
        assert!(caps.image_input);
        assert!(!caps.reasoning);
        assert_eq!(
            caps.cost,
            Some(ModelCostRates {
                input: 0.0,
                output: 0.0,
                cache_read: None,
                cache_write: None,
            })
        );
    }

    #[test]
    fn user_entry_text_only_input_enables_image_demotion() {
        let model = with_json(
            r#"{ "providers": { "lm": {
                "baseUrl": "http://h", "api": "openai-completions",
                "models": [{ "id": "text-only", "input": ["text"] }]
            } } }"#,
            "lm/text-only",
        );
        // resolve_entry must yield the positive "no vision" signal that
        // gates image demotion in prepare_messages.
        assert_eq!(resolve_entry(&model).image_input, Some(false));
    }

    fn levels_for(api: &str, model: &str) -> Vec<(ThinkingLevel, Option<String>)> {
        let json = format!(
            r#"{{ "providers": {{ "p": {{ "baseUrl": "http://h", "api": "{api}",
                "models": [{model}] }} }} }}"#
        );
        lookup_capabilities(&with_json(&json, "p/m")).thinking_levels
    }

    #[test]
    fn reasoning_true_gives_per_api_default_levels() {
        use ThinkingLevel::*;
        assert_eq!(
            levels_for("openai-completions", r#"{ "id": "m", "reasoning": true }"#),
            vec![
                (Minimal, Some("minimal".to_string())),
                (Low, Some("low".to_string())),
                (Medium, Some("medium".to_string())),
                (High, Some("high".to_string())),
            ]
        );
        assert_eq!(
            levels_for("anthropic-messages", r#"{ "id": "m", "reasoning": true }"#),
            vec![(Minimal, None), (Low, None), (Medium, None), (High, None)]
        );
    }

    #[test]
    fn thinking_level_map_edits_levels() {
        use ThinkingLevel::*;
        // null removes a level, a string sets its parameter, and xhigh/max
        // become available only when mapped.
        assert_eq!(
            levels_for(
                "anthropic-messages",
                r#"{ "id": "m", "reasoning": true,
                     "thinkingLevelMap": { "minimal": null, "high": "high", "max": "max" } }"#
            ),
            vec![
                (Low, None),
                (Medium, None),
                (High, Some("high".to_string())),
                (Max, Some("max".to_string())),
            ]
        );
        // A map alone (no `reasoning`) enables just the levels it names.
        assert_eq!(
            levels_for(
                "openai-completions",
                r#"{ "id": "m", "thinkingLevelMap": { "low": "low", "xhigh": "xhigh" } }"#
            ),
            vec![
                (Low, Some("low".to_string())),
                (XHigh, Some("xhigh".to_string()))
            ]
        );
        assert!(
            levels_for("openai-completions", r#"{ "id": "m", "reasoning": false }"#).is_empty()
        );
    }

    #[test]
    fn user_entry_can_turn_off_builtin_thinking() {
        let caps = lookup_capabilities(&with_json(
            r#"{ "providers": { "openai": { "models": [{ "id": "gpt-5", "reasoning": false }] } } }"#,
            "openai/gpt-5",
        ));
        assert!(!caps.reasoning);
        assert!(caps.thinking_levels.is_empty());
    }

    #[test]
    fn max_request_clamps_to_highest_supported_level() {
        use ThinkingLevel::*;
        let unmapped = levels_for("openai-completions", r#"{ "id": "m", "reasoning": true }"#);
        assert_eq!(
            clamp_thinking_level(Some(Max), &unmapped),
            Some((High, Some("high".to_string())))
        );
        let mapped = levels_for(
            "openai-completions",
            r#"{ "id": "m", "reasoning": true, "thinkingLevelMap": { "xhigh": "xhigh", "max": "max" } }"#,
        );
        assert_eq!(
            clamp_thinking_level(Some(Max), &mapped),
            Some((Max, Some("max".to_string())))
        );
    }

    // -- clamping --

    #[test]
    fn clamp_unset_returns_none() {
        assert_eq!(clamp_max_tokens(0, Some(64_000)), None);
        assert_eq!(clamp_max_tokens(-1, Some(64_000)), None);
        assert_eq!(clamp_max_tokens(-1, None), None);
    }

    #[test]
    fn clamp_above_limit() {
        assert_eq!(clamp_max_tokens(999_999, Some(64_000)), Some(64_000));
    }

    #[test]
    fn clamp_below_limit_kept() {
        assert_eq!(clamp_max_tokens(4096, Some(64_000)), Some(4096));
    }

    #[test]
    fn clamp_unknown_model_not_clamped() {
        assert_eq!(clamp_max_tokens(999_999, None), Some(999_999));
    }

    #[test]
    fn clamp_saturates_above_u32() {
        assert_eq!(clamp_max_tokens(i64::MAX, None), Some(u32::MAX));
        assert_eq!(clamp_max_tokens(i64::MAX, Some(64_000)), Some(64_000));
    }

    // -- thinking level parsing and clamping --

    #[test]
    fn thinking_level_parse_values() {
        assert_eq!(
            ThinkingLevel::parse("minimal"),
            Some(ThinkingLevel::Minimal)
        );
        assert_eq!(ThinkingLevel::parse("low"), Some(ThinkingLevel::Low));
        assert_eq!(ThinkingLevel::parse("medium"), Some(ThinkingLevel::Medium));
        assert_eq!(ThinkingLevel::parse("high"), Some(ThinkingLevel::High));
        assert_eq!(ThinkingLevel::parse("xhigh"), Some(ThinkingLevel::XHigh));
        assert_eq!(ThinkingLevel::parse("max"), Some(ThinkingLevel::Max));
        assert_eq!(ThinkingLevel::parse("off"), None);
        assert_eq!(ThinkingLevel::parse(""), None);
        assert_eq!(ThinkingLevel::parse("HIGH"), None);
    }

    #[test]
    fn clamp_thinking_exact_match() {
        let supported = default_thinking_levels(ProviderKind::Claude);
        assert_eq!(
            clamp_thinking_level(Some(ThinkingLevel::Medium), &supported),
            Some((ThinkingLevel::Medium, None))
        );
    }

    #[test]
    fn clamp_thinking_rounds_up_to_nearest() {
        // Adaptive models have no Minimal; the nearest supported level is Low.
        let supported = adaptive_levels(true);
        assert_eq!(
            clamp_thinking_level(Some(ThinkingLevel::Minimal), &supported),
            Some((ThinkingLevel::Low, Some("low".to_string())))
        );
    }

    #[test]
    fn clamp_thinking_rounds_down_to_nearest() {
        let supported = vec![(ThinkingLevel::Low, Some("low".to_string()))];
        assert_eq!(
            clamp_thinking_level(Some(ThinkingLevel::High), &supported),
            Some((ThinkingLevel::Low, Some("low".to_string())))
        );
    }

    #[test]
    fn clamp_thinking_tie_prefers_lower_level() {
        // Medium is equidistant from Low and High; the cheaper Low wins.
        let supported = vec![(ThinkingLevel::Low, None), (ThinkingLevel::High, None)];
        assert_eq!(
            clamp_thinking_level(Some(ThinkingLevel::Medium), &supported),
            Some((ThinkingLevel::Low, None))
        );
        // XHigh sits between High and Max on a model without it.
        let supported = adaptive_levels(false);
        assert_eq!(
            clamp_thinking_level(Some(ThinkingLevel::XHigh), &supported),
            Some((ThinkingLevel::High, Some("high".to_string())))
        );
    }

    #[test]
    fn clamp_thinking_unsupported_model_is_off() {
        assert_eq!(clamp_thinking_level(Some(ThinkingLevel::High), &[]), None);
    }

    #[test]
    fn clamp_thinking_off_stays_off() {
        assert_eq!(
            clamp_thinking_level(None, &default_thinking_levels(ProviderKind::Claude)),
            None
        );
    }

    // -- serde --

    #[test]
    fn thinking_level_serde_roundtrip() {
        for (level, s) in [
            (ThinkingLevel::Minimal, "\"minimal\""),
            (ThinkingLevel::Low, "\"low\""),
            (ThinkingLevel::Medium, "\"medium\""),
            (ThinkingLevel::High, "\"high\""),
            (ThinkingLevel::XHigh, "\"xhigh\""),
            (ThinkingLevel::Max, "\"max\""),
        ] {
            assert_eq!(serde_json::to_string(&level).expect("serialize"), s);
            let back: ThinkingLevel = serde_json::from_str(s).expect("deserialize");
            assert_eq!(back, level);
            assert_eq!(level.as_str(), s.trim_matches('"'));
        }
    }
}
