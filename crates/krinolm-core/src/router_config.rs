//! `router.yaml`: model catalog, tiers, profiles and rules.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::report::Price;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterConfig {
    /// Profile used when the client asks for a concrete model (not `router/<profile>`).
    pub default_profile: String,
    /// Concrete models the router may choose.
    pub models: BTreeMap<String, ModelSpec>,
    /// Model-name prefix -> rank, to rank requested models that are not in
    /// `models` (e.g. older versions the client still uses).
    #[serde(default)]
    pub families: BTreeMap<String, u8>,
    pub tiers: BTreeMap<String, TierSpec>,
    pub profiles: BTreeMap<String, ProfileSpec>,
    #[serde(default)]
    pub session: SessionSpec,
    /// Spending and usage limits (see `budget.rs`).
    #[serde(default)]
    pub budgets: Vec<BudgetSpec>,
    /// Upstreams other than Anthropic (see `providers.rs`).
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderSpec>,
}

/// A provider serving Claude through the Messages API format.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderSpec {
    pub kind: ProviderKind,
    /// AWS region of the endpoint (`https://bedrock-mantle.<region>.api.aws`).
    pub region: String,
    #[serde(default)]
    pub auth: ProviderAuth,
    /// AWS CLI profile for `auth: aws_profile` (absent = the default chain).
    #[serde(default)]
    pub profile: Option<String>,
    /// Environment variable holding a Bedrock API key, for `auth: bearer_env`.
    #[serde(default)]
    pub bearer_env: Option<String>,
    /// Whether to pass the client's `anthropic-beta` header on.
    #[serde(default)]
    pub anthropic_beta: BetaPolicy,
    /// Overrides the endpoint URL (private endpoints, tests).
    #[serde(default)]
    pub endpoint: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Claude in Amazon Bedrock: Messages API at /anthropic/v1/messages.
    BedrockMantle,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuth {
    /// SigV4 with credentials from the AWS CLI (`aws configure export-credentials`).
    #[default]
    AwsProfile,
    /// `Authorization: Bearer` with an Amazon Bedrock API key from an environment variable.
    BearerEnv,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BetaPolicy {
    #[default]
    Forward,
    Drop,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    /// 1 = smallest/cheapest. Used for "never above" comparisons.
    pub rank: u8,
    pub context_window: u64,
    pub max_output: u64,
    #[serde(default = "yes")]
    pub thinking: bool,
    /// `thinking.type` values the model accepts. A request whose thinking type
    /// is not listed is adapted when routed to this model.
    #[serde(default = "default_thinking_modes")]
    pub thinking_modes: Vec<ThinkingMode>,
    /// Accepts `tool_choice` of type `any` / `tool`. If not, requests that
    /// force a tool are never routed to this model.
    #[serde(default = "yes")]
    pub forced_tool_choice: bool,
    /// Accepts `temperature`, `top_p`, `top_k`. If not, they are removed
    /// when a request is routed to this model.
    #[serde(default = "yes")]
    pub sampling_params: bool,
    /// Models to try, in order, when this one is overloaded or rate limited
    /// (active mode only).
    #[serde(default)]
    pub fallback_to: Vec<String>,
    #[serde(default)]
    pub price: Option<Price>,
    /// Name of an entry in `providers`; absent = Anthropic (the proxy's upstream).
    #[serde(default)]
    pub provider: Option<String>,
    /// Model id sent to the provider (e.g. `anthropic.claude-opus-5-5` on
    /// Bedrock). Required with `provider`.
    #[serde(default)]
    pub upstream_model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingMode {
    Adaptive,
    Enabled,
    Disabled,
    BetweenTools,
}

impl ThinkingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThinkingMode::Adaptive => "adaptive",
            ThinkingMode::Enabled => "enabled",
            ThinkingMode::Disabled => "disabled",
            ThinkingMode::BetweenTools => "between_tools",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "adaptive" => Some(ThinkingMode::Adaptive),
            "enabled" => Some(ThinkingMode::Enabled),
            "disabled" => Some(ThinkingMode::Disabled),
            "between_tools" => Some(ThinkingMode::BetweenTools),
            _ => None,
        }
    }
}

fn default_thinking_modes() -> Vec<ThinkingMode> {
    vec![ThinkingMode::Adaptive]
}

/// `output_config.effort` levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(&self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierSpec {
    pub model: String,
    /// Sets `output_config.effort` when a request is routed to this tier.
    /// If omitted, the client's effort (or the model default) is kept.
    #[serde(default)]
    pub effort: Option<Effort>,
    /// Removed: 5-series models reject `budget_tokens`. Kept only to give a
    /// clear error for configs written for Step 2.
    #[serde(default)]
    pub thinking_budget: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientModelPolicy {
    /// Keep the model the client asked for.
    Honor,
    /// Rules decide, whatever the client asked for.
    Override,
    /// Rules decide, but never above the model the client asked for.
    #[default]
    DowngradeOnly,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSpec {
    #[serde(default)]
    pub client_model_policy: ClientModelPolicy,
    /// Keep one model per conversation (protects the prompt cache).
    #[serde(default = "yes")]
    pub sticky: bool,
    /// With sticky on, allow a later turn to move the session to a higher rank
    /// when an explicit rule (not the default tier) asks for it.
    #[serde(default = "yes")]
    pub allow_escalation: bool,
    #[serde(default)]
    pub rules: Vec<RuleSpec>,
    pub default_tier: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSpec {
    pub name: String,
    pub when: Condition,
    pub tier: String,
}

/// Inclusive numeric range; either bound may be omitted.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub min: Option<u64>,
    pub max: Option<u64>,
}

impl Range {
    pub fn contains(&self, v: u64) -> bool {
        self.min.is_none_or(|m| v >= m) && self.max.is_none_or(|m| v <= m)
    }
}

/// All the conditions present must hold (AND). Regexes are case-insensitive.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub context_tokens: Option<Range>,
    pub max_tokens: Option<Range>,
    pub message_count: Option<Range>,
    pub user_turns: Option<Range>,
    pub tool_count: Option<Range>,
    pub tools: Option<bool>,
    pub thinking: Option<bool>,
    pub images: Option<bool>,
    pub in_tool_loop: Option<bool>,
    pub requested_model: Option<String>,
    pub last_user_message: Option<String>,
    pub system_prompt: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSpec {
    /// A session not seen for this long is forgotten.
    #[serde(default = "default_ttl")]
    pub ttl_minutes: u64,
}

/// A spending or usage limit over a calendar window (local time).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BudgetSpec {
    pub name: String,
    /// What the budget covers; empty = every /v1/messages request.
    #[serde(default)]
    pub scope: BudgetScope,
    pub window: BudgetWindow,
    #[serde(default)]
    pub metric: BudgetMetric,
    /// USD for `cost_usd`, a count for `requests`.
    pub limit: f64,
    /// Fractions of the limit that trigger a notification (default 0.8).
    #[serde(default = "default_warn_at")]
    pub warn_at: Vec<f64>,
    #[serde(default)]
    pub mode: BudgetMode,
    /// Required with `mode: enforce`.
    #[serde(default)]
    pub on_exceed: Option<OnExceed>,
    /// Tier for new conversations once the budget is used up (`on_exceed: downgrade`).
    #[serde(default)]
    pub downgrade_to: Option<String>,
}

fn default_warn_at() -> Vec<f64> {
    vec![0.8]
}

/// All fields present must match (by model actually served, profile, tier).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BudgetScope {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum BudgetWindow {
    Day,
    Week,
    Month,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum BudgetMetric {
    #[default]
    CostUsd,
    Requests,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum BudgetMode {
    /// Notify only.
    #[default]
    Soft,
    /// Notify and act (`on_exceed`), in active mode.
    Enforce,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum OnExceed {
    /// New conversations in scope go to `downgrade_to`; running ones keep their model.
    Downgrade,
    /// Every request in scope is refused until the window resets.
    Block,
}

impl BudgetScope {
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.profile.is_none() && self.tier.is_none()
    }
}

impl Default for SessionSpec {
    fn default() -> Self {
        Self {
            ttl_minutes: default_ttl(),
        }
    }
}

fn yes() -> bool {
    true
}
fn default_ttl() -> u64 {
    120
}

/// Rule with its regexes compiled.
#[derive(Debug, Clone)]
pub struct CompiledRule {
    pub name: String,
    pub tier: String,
    pub when: Condition,
    pub requested_model: Option<Regex>,
    pub last_user_message: Option<Regex>,
    pub system_prompt: Option<Regex>,
}

fn compile(pattern: &Option<String>, rule: &str, field: &str) -> Result<Option<Regex>> {
    pattern
        .as_deref()
        .map(|p| {
            Regex::new(&format!("(?i){p}"))
                .with_context(|| format!("rule '{rule}': invalid regex in '{field}'"))
        })
        .transpose()
}

/// A config problem with its position in the YAML, when known.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError {
    pub message: String,
    /// 1-based line.
    pub line: Option<u32>,
    pub column: Option<u32>,
}

/// Finds the line of a semantic error by looking for the names it quotes
/// (most specific last), e.g. "rule 'debug': unknown tier 'huge'" -> 'huge'.
fn locate(raw: &str, message: &str) -> Option<u32> {
    let quoted: Vec<&str> = message
        .split('\'')
        .skip(1)
        .step_by(2)
        .filter(|q| !q.is_empty())
        .collect();
    for token in quoted.iter().rev() {
        let found = raw.lines().position(|l| {
            let code = l.split('#').next().unwrap_or("");
            code.split(|c: char| !(c.is_alphanumeric() || "-_./".contains(c)))
                .any(|w| w == *token)
        });
        if let Some(i) = found {
            return Some(i as u32 + 1);
        }
    }
    None
}

impl RouterConfig {
    /// Parses and validates, reporting where the problem is. Used by editors.
    pub fn check(raw: &str) -> std::result::Result<Self, ConfigError> {
        let cfg: RouterConfig = serde_yaml::from_str(raw).map_err(|e| ConfigError {
            message: e.to_string(),
            line: e.location().map(|l| l.line() as u32),
            column: e.location().map(|l| l.column() as u32),
        })?;
        cfg.validate().map_err(|e| {
            let message = format!("{e:#}");
            ConfigError {
                line: locate(raw, &message),
                column: None,
                message,
            }
        })?;
        Ok(cfg)
    }

    /// Things that are valid but probably not intended.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        let unpriced: Vec<&str> = self
            .models
            .iter()
            .filter(|(_, m)| m.price.is_none())
            .map(|(n, _)| n.as_str())
            .collect();
        if !unpriced.is_empty() {
            w.push(format!(
                "no price for {}: costs for these models are not estimated",
                unpriced.join(", ")
            ));
        }
        for b in &self.budgets {
            if b.mode == BudgetMode::Soft && b.on_exceed.is_some() {
                w.push(format!(
                    "budget '{}': 'on_exceed' has no effect with mode 'soft' (notifications only)",
                    b.name
                ));
            }
            if b.metric == BudgetMetric::CostUsd {
                let in_scope: Vec<&str> = self
                    .models
                    .iter()
                    .filter(|(name, m)| {
                        m.price.is_none()
                            && b.scope.model.as_deref().is_none_or(|s| s == name.as_str())
                    })
                    .map(|(n, _)| n.as_str())
                    .collect();
                if !in_scope.is_empty() {
                    w.push(format!(
                        "budget '{}': no price for {}, so their spending does not count towards it",
                        b.name,
                        in_scope.join(", ")
                    ));
                }
            }
        }
        for (pname, p) in &self.profiles {
            let n = p.rules.len();
            for (i, r) in p.rules.iter().enumerate() {
                let c = &r.when;
                let catch_all = c.context_tokens.is_none()
                    && c.max_tokens.is_none()
                    && c.message_count.is_none()
                    && c.user_turns.is_none()
                    && c.tool_count.is_none()
                    && c.tools.is_none()
                    && c.thinking.is_none()
                    && c.images.is_none()
                    && c.in_tool_loop.is_none()
                    && c.requested_model.is_none()
                    && c.last_user_message.is_none()
                    && c.system_prompt.is_none();
                if catch_all && i + 1 < n {
                    w.push(format!(
                        "profile '{pname}': rule '{}' matches every request, so the {} rule(s) after it never run",
                        r.name,
                        n - i - 1
                    ));
                }
            }
        }
        w
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading router config {}", path.display()))?;
        Self::from_yaml(&raw).with_context(|| format!("in {}", path.display()))
    }

    pub fn from_yaml(raw: &str) -> Result<Self> {
        let cfg: RouterConfig = serde_yaml::from_str(raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.models.is_empty() {
            bail!("'models' is empty");
        }
        for (name, t) in &self.tiers {
            if !self.models.contains_key(&t.model) {
                bail!("tier '{name}' uses unknown model '{}'", t.model);
            }
            if t.thinking_budget.is_some() {
                bail!(
                    "tier '{name}': 'thinking_budget' is no longer supported (5-series models reject \
                     budget_tokens). Use 'effort: low|medium|high|xhigh|max' instead"
                );
            }
        }
        self.validate_providers()?;
        for (name, m) in &self.models {
            if m.thinking_modes.is_empty() {
                bail!("model '{name}': 'thinking_modes' must list at least one mode");
            }
            for f in &m.fallback_to {
                if !self.models.contains_key(f) {
                    bail!("model '{name}': fallback_to '{f}' is not in 'models'");
                }
                if f == name {
                    bail!("model '{name}': fallback_to cannot point to itself");
                }
            }
        }
        if !self.profiles.contains_key(&self.default_profile) {
            bail!(
                "default_profile '{}' is not defined in 'profiles'",
                self.default_profile
            );
        }
        self.validate_budgets()?;
        for (pname, p) in &self.profiles {
            if !self.tiers.contains_key(&p.default_tier) {
                bail!(
                    "profile '{pname}': unknown default_tier '{}'",
                    p.default_tier
                );
            }
            for r in &p.rules {
                if !self.tiers.contains_key(&r.tier) {
                    bail!(
                        "profile '{pname}', rule '{}': unknown tier '{}'",
                        r.name,
                        r.tier
                    );
                }
            }
            p.compiled_rules()?;
        }
        Ok(())
    }

    fn validate_providers(&self) -> Result<()> {
        let simple = |v: &str| {
            !v.is_empty()
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        for (name, p) in &self.providers {
            if name == "anthropic" {
                bail!("provider name 'anthropic' is reserved: models without 'provider' already use Anthropic");
            }
            if !(simple(&p.region)
                && p.region
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
            {
                bail!(
                    "provider '{name}': '{}' is not an AWS region (e.g. eu-central-1)",
                    p.region
                );
            }
            match (p.auth, &p.bearer_env, &p.profile) {
                (ProviderAuth::BearerEnv, None, _) => {
                    bail!("provider '{name}': 'auth: bearer_env' needs 'bearer_env: <ENV_VAR>'")
                }
                (ProviderAuth::BearerEnv, Some(v), _)
                    if !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        || v.is_empty() =>
                {
                    bail!("provider '{name}': '{v}' is not an environment variable name")
                }
                (ProviderAuth::BearerEnv, _, Some(_)) => {
                    bail!("provider '{name}': 'profile' only applies to 'auth: aws_profile'")
                }
                (ProviderAuth::AwsProfile, Some(_), _) => {
                    bail!("provider '{name}': 'bearer_env' only applies to 'auth: bearer_env'")
                }
                (ProviderAuth::AwsProfile, _, Some(pr)) if !simple(pr) || pr.starts_with('-') => {
                    bail!("provider '{name}': '{pr}' is not a valid AWS profile name")
                }
                _ => {}
            }
            if let Some(e) = &p.endpoint {
                let loopback =
                    e.starts_with("http://127.0.0.1") || e.starts_with("http://localhost");
                if !(e.starts_with("https://") || loopback) || e.ends_with('/') {
                    bail!("provider '{name}': endpoint must be an https:// URL without a trailing slash");
                }
            }
        }
        for (name, m) in &self.models {
            match (&m.provider, &m.upstream_model) {
                (Some(p), _) if !self.providers.contains_key(p) => {
                    bail!("model '{name}': provider '{p}' is not in 'providers'")
                }
                (Some(_), None) => bail!(
                    "model '{name}': a model with 'provider' needs 'upstream_model' (e.g. anthropic.claude-opus-5-5)"
                ),
                (None, Some(_)) => {
                    bail!("model '{name}': 'upstream_model' only applies to models with 'provider'")
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn validate_budgets(&self) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for b in &self.budgets {
            let n = b.name.trim();
            if n.is_empty() {
                bail!("every budget needs a 'name'");
            }
            if !seen.insert(n.to_string()) {
                bail!("budget '{n}' is defined twice");
            }
            if !(b.limit.is_finite() && b.limit > 0.0) {
                bail!("budget '{n}': 'limit' must be a number above 0");
            }
            if b.metric == BudgetMetric::Requests && b.limit.fract() != 0.0 {
                bail!("budget '{n}': a 'requests' limit must be a whole number");
            }
            for w in &b.warn_at {
                if !(*w > 0.0 && *w < 1.0) {
                    bail!(
                        "budget '{n}': warn_at values are fractions of the limit, between 0 and 1 (e.g. 0.8), got {w}"
                    );
                }
            }
            if let Some(m) = &b.scope.model {
                if !self.models.contains_key(m) {
                    bail!("budget '{n}': scope model '{m}' is not in 'models'");
                }
            }
            if let Some(p) = &b.scope.profile {
                if !self.profiles.contains_key(p) {
                    bail!("budget '{n}': scope profile '{p}' is not in 'profiles'");
                }
            }
            if let Some(t) = &b.scope.tier {
                if !self.tiers.contains_key(t) {
                    bail!("budget '{n}': scope tier '{t}' is not in 'tiers'");
                }
            }
            match (b.mode, b.on_exceed, &b.downgrade_to) {
                (BudgetMode::Enforce, None, _) => bail!(
                    "budget '{n}': mode 'enforce' needs 'on_exceed: downgrade' (with 'downgrade_to: <tier>') or 'on_exceed: block'"
                ),
                (_, Some(OnExceed::Downgrade), None) => {
                    bail!("budget '{n}': 'on_exceed: downgrade' needs 'downgrade_to: <tier>'")
                }
                (_, Some(OnExceed::Downgrade), Some(t)) if !self.tiers.contains_key(t) => {
                    bail!("budget '{n}': downgrade_to '{t}' is not in 'tiers'")
                }
                (_, Some(OnExceed::Block), Some(_)) => {
                    bail!("budget '{n}': 'downgrade_to' only applies to 'on_exceed: downgrade'")
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Rank of a model name: exact catalog entry, else longest family prefix.
    pub fn rank_of(&self, model: &str) -> Option<u8> {
        if let Some(m) = self.models.get(model) {
            return Some(m.rank);
        }
        self.families
            .iter()
            .filter(|(prefix, _)| model.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, r)| *r)
    }
}

impl ProfileSpec {
    pub fn compiled_rules(&self) -> Result<Vec<CompiledRule>> {
        self.rules
            .iter()
            .map(|r| {
                Ok(CompiledRule {
                    name: r.name.clone(),
                    tier: r.tier.clone(),
                    requested_model: compile(&r.when.requested_model, &r.name, "requested_model")?,
                    last_user_message: compile(
                        &r.when.last_user_message,
                        &r.name,
                        "last_user_message",
                    )?,
                    system_prompt: compile(&r.when.system_prompt, &r.name, "system_prompt")?,
                    when: r.when.clone(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../router.example.yaml");

    #[test]
    fn example_config_is_valid() {
        let cfg = RouterConfig::from_yaml(EXAMPLE).expect("example config must load");
        assert!(cfg.profiles.contains_key(&cfg.default_profile));
        assert_eq!(cfg.rank_of("claude-sonnet-5"), Some(2), "family fallback");
    }

    #[test]
    fn check_reports_positions_and_warnings() {
        let syntax = "default_profile: p\nmodels: [\n";
        let e = RouterConfig::check(syntax).unwrap_err();
        assert!(e.line.is_some(), "{e:?}");

        let semantic = r#"
default_profile: p
models: { m: { rank: 1, context_window: 1000, max_output: 100 } }
tiers: { small: { model: m } }
profiles:
  p:
    default_tier: small
    rules:
      - { name: r, when: {}, tier: huge }
"#;
        let e = RouterConfig::check(semantic).unwrap_err();
        assert!(e.message.contains("unknown tier 'huge'"));
        assert_eq!(e.line, Some(9), "points at the rule using the unknown tier");

        let catch_all = semantic.replace(
            "tier: huge }",
            "tier: small }\n      - { name: never, when: { tools: true }, tier: small }",
        );
        let cfg = RouterConfig::check(&catch_all).unwrap();
        let w = cfg.warnings();
        assert!(
            w.iter()
                .any(|w| w.contains("rule 'r' matches every request")),
            "{w:?}"
        );
        assert!(w.iter().any(|w| w.contains("no price for m")), "{w:?}");
        assert!(RouterConfig::check(EXAMPLE).unwrap().warnings().is_empty());
    }

    #[test]
    fn rejects_unknown_tier() {
        let bad = r#"
default_profile: p
models: { m: { rank: 1, context_window: 1000, max_output: 100 } }
tiers: { small: { model: m } }
profiles:
  p: { default_tier: small, rules: [ { name: r, when: {}, tier: huge } ] }
"#;
        let err = RouterConfig::from_yaml(bad).unwrap_err().to_string();
        assert!(err.contains("unknown tier 'huge'"), "{err}");
    }

    #[test]
    fn rejects_bad_regex_and_unknown_fields() {
        let bad_regex = r#"
default_profile: p
models: { m: { rank: 1, context_window: 1000, max_output: 100 } }
tiers: { small: { model: m } }
profiles:
  p: { default_tier: small, rules: [ { name: r, when: { last_user_message: "(" }, tier: small } ] }
"#;
        assert!(RouterConfig::from_yaml(bad_regex).is_err());
        let typo = r#"
default_profile: p
models: { m: { rank: 1, context_window: 1000, max_output: 100 } }
tiers: { small: { model: m } }
profiles:
  p: { default_tier: small, rules: [ { name: r, when: { context_token: { min: 1 } }, tier: small } ] }
"#;
        assert!(
            RouterConfig::from_yaml(typo).is_err(),
            "typos in conditions must not be silently ignored"
        );
    }

    #[test]
    fn providers_are_validated() {
        let base = include_str!("../../../router.example.yaml");
        let with = |extra_model: &str, providers: &str| {
            let y = base.replace(
                "\n\n# Ranks for requested models",
                &format!(
                    "\n{extra_model}\n\nproviders:\n{providers}\n\n# Ranks for requested models"
                ),
            );
            RouterConfig::from_yaml(&y)
                .map(|_| ())
                .map_err(|e| format!("{e:#}"))
        };
        let model = "  opus@bedrock: { provider: bedrock, upstream_model: anthropic.claude-opus-5-5, rank: 3, context_window: 1000000, max_output: 128000 }";
        assert!(with(
            model,
            "  bedrock: { kind: bedrock_mantle, region: eu-central-1 }"
        )
        .is_ok());
        assert!(with(model, "  bedrock: { kind: bedrock_mantle, region: eu-central-1, auth: bearer_env, bearer_env: AWS_BEARER_TOKEN_BEDROCK }").is_ok());
        let err = with(
            model,
            "  other: { kind: bedrock_mantle, region: eu-central-1 }",
        )
        .unwrap_err();
        assert!(
            err.contains("provider 'bedrock' is not in 'providers'"),
            "{err}"
        );
        let err = with(
            model,
            "  bedrock: { kind: bedrock_mantle, region: \"eu central\" }",
        )
        .unwrap_err();
        assert!(err.contains("not an AWS region"), "{err}");
        let err = with(
            model,
            "  bedrock: { kind: bedrock_mantle, region: eu-central-1, auth: bearer_env }",
        )
        .unwrap_err();
        assert!(err.contains("needs 'bearer_env"), "{err}");
        let err = with(model, "  bedrock: { kind: bedrock_mantle, region: eu-central-1, endpoint: \"http://example.com\" }").unwrap_err();
        assert!(err.contains("https://"), "{err}");
        let no_id = "  opus@bedrock: { provider: bedrock, rank: 3, context_window: 1000000, max_output: 128000 }";
        let err = with(
            no_id,
            "  bedrock: { kind: bedrock_mantle, region: eu-central-1 }",
        )
        .unwrap_err();
        assert!(err.contains("needs 'upstream_model'"), "{err}");
        let err = with(
            model,
            "  anthropic: { kind: bedrock_mantle, region: eu-central-1 }",
        )
        .unwrap_err();
        assert!(
            err.contains("reserved") || err.contains("not in 'providers'"),
            "{err}"
        );
    }
}
