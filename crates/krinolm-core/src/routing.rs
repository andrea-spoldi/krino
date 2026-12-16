//! Rule engine: turns request features into a routing decision.
//!
//! Order of evaluation:
//! 1. profile: `router/<name>` in the model field, else `default_profile`
//! 2. client model policy (honor / override / downgrade_only)
//! 3. rules, first match wins, else the profile's default tier
//! 4. constraints: context window, forced tool use
//! 5. downgrade_only cap: never above the requested model
//! 6. session: a conversation keeps one model. The router chooses only at the
//!    start of a conversation; later turns are pinned, and move up only when an
//!    explicit rule (not the default tier) asks for a higher rank. A conversation already in progress that the
//!    router has never seen keeps the client's model.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::features::RequestFeatures;
use crate::router_config::{ClientModelPolicy, CompiledRule, Effort, ProfileSpec, RouterConfig};

pub const ROUTER_PREFIX: &str = "router/";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Decision {
    pub profile: String,
    /// Rule name, or a reserved reason: default, policy:honor, unknown_model,
    /// sticky, sticky:escalated:<rule>, capped:requested, constraint:kept_requested,
    /// conversation_in_progress.
    pub rule: String,
    /// Tier name, or "-" when the requested model is kept as is.
    pub tier: String,
    pub model: String,
    /// Effort to set on the request (from the tier), if any.
    pub effort: Option<Effort>,
    /// Human-readable explanation, for logs.
    pub reason: String,
}

/// Where the engine looks up the model a conversation was last routed to,
/// when it is not in memory (e.g. after a restart).
pub trait SessionHistory: Send + Sync {
    fn last_model(&self, session_key: &str) -> Option<String>;
}

struct Profile {
    spec: ProfileSpec,
    rules: Vec<CompiledRule>,
}

#[derive(Debug, Clone)]
struct SessionState {
    model: String,
    tier: String,
    effort: Option<Effort>,
    last_seen: Instant,
}

/// Everything derived from one config; replaced as a whole on reload.
struct Compiled {
    cfg: Arc<RouterConfig>,
    profiles: HashMap<String, Profile>,
    ttl: Duration,
}

impl Compiled {
    fn build(cfg: RouterConfig) -> anyhow::Result<Self> {
        let profiles = cfg
            .profiles
            .iter()
            .map(|(name, spec)| {
                Ok((
                    name.clone(),
                    Profile {
                        spec: spec.clone(),
                        rules: spec.compiled_rules()?,
                    },
                ))
            })
            .collect::<anyhow::Result<_>>()?;
        let ttl = Duration::from_secs(cfg.session.ttl_minutes * 60);
        Ok(Self {
            cfg: Arc::new(cfg),
            profiles,
            ttl,
        })
    }
}

pub struct Engine {
    compiled: RwLock<Arc<Compiled>>,
    /// Survives config reloads: conversations keep their model.
    sessions: Mutex<HashMap<String, SessionState>>,
    history: Option<Box<dyn SessionHistory>>,
}

/// What the rules picked before session handling.
#[derive(Debug, Clone)]
struct Pick {
    rule: String,
    tier: String,
    model: String,
    effort: Option<Effort>,
    reason: String,
}

impl Engine {
    pub fn new(cfg: RouterConfig) -> anyhow::Result<Self> {
        Ok(Self {
            compiled: RwLock::new(Arc::new(Compiled::build(cfg)?)),
            sessions: Mutex::new(HashMap::new()),
            history: None,
        })
    }

    fn snapshot(&self) -> Arc<Compiled> {
        self.compiled.read().expect("engine lock").clone()
    }

    /// Swaps in a new config. Sticky sessions are kept: a conversation stays
    /// on its model even if the new rules would pick another one.
    pub fn reload(&self, cfg: RouterConfig) -> anyhow::Result<()> {
        let compiled = Arc::new(Compiled::build(cfg)?);
        *self.compiled.write().expect("engine lock") = compiled;
        Ok(())
    }

    /// Lets the engine recover a conversation's model after a restart.
    pub fn with_history(mut self, history: Box<dyn SessionHistory>) -> Self {
        self.history = Some(history);
        self
    }

    /// The config in use (a snapshot: a later reload does not change it).
    pub fn config(&self) -> Arc<RouterConfig> {
        self.snapshot().cfg.clone()
    }

    /// Decides and records the session state.
    pub fn decide(&self, f: &RequestFeatures) -> Decision {
        self.decide_at(f, Instant::now(), true)
    }

    /// Decides at a given instant (records the session). Used by replay to
    /// simulate time, so session TTLs behave as they did.
    pub fn decide_at_instant(&self, f: &RequestFeatures, now: Instant) -> Decision {
        self.decide_at(f, now, true)
    }

    /// True if the profile `f` would use has rules that read prompt text
    /// (`last_user_message` / `system_prompt`).
    pub fn text_rules(&self, f: &RequestFeatures) -> (bool, bool) {
        let c = self.snapshot();
        let name = f
            .model
            .as_deref()
            .and_then(|m| m.strip_prefix(ROUTER_PREFIX))
            .filter(|p| c.profiles.contains_key(*p))
            .unwrap_or(&c.cfg.default_profile);
        let rules = &c.profiles[name].rules;
        (
            rules.iter().any(|r| r.last_user_message.is_some()),
            rules.iter().any(|r| r.system_prompt.is_some()),
        )
    }

    /// Decides without touching session state (e.g. for count_tokens).
    pub fn peek(&self, f: &RequestFeatures) -> Decision {
        self.decide_at(f, Instant::now(), false)
    }

    fn decide_at(&self, f: &RequestFeatures, now: Instant, commit: bool) -> Decision {
        let c = self.snapshot();
        let requested = f.model.clone().unwrap_or_default();
        let (profile_name, via_router_model, mut note) = match requested.strip_prefix(ROUTER_PREFIX)
        {
            Some(p) if c.profiles.contains_key(p) => (p.to_string(), true, String::new()),
            Some(p) => (
                c.cfg.default_profile.clone(),
                true,
                format!("unknown profile '{p}', using default; "),
            ),
            None => (c.cfg.default_profile.clone(), false, String::new()),
        };
        let profile = &c.profiles[&profile_name];
        let requested_rank = if via_router_model {
            None
        } else {
            c.cfg.rank_of(&requested)
        };

        let keep = |rule: &str, reason: String| Decision {
            profile: profile_name.clone(),
            rule: rule.to_string(),
            tier: "-".to_string(),
            model: requested.clone(),
            effort: None,
            reason,
        };

        if !via_router_model {
            if requested_rank.is_none() {
                return keep(
                    "unknown_model",
                    format!("{note}'{requested}' not in catalog: kept"),
                );
            }
            if profile.spec.client_model_policy == ClientModelPolicy::Honor {
                return keep("policy:honor", format!("{note}client model honored"));
            }
        }

        // 3. rules
        let mut pick = c.pick_by_rules(profile, f);

        // 4. constraints
        if !c.fits(&pick.model, f) {
            match c.smallest_fitting_tier(c.rank(&pick.model), f) {
                Some((tier, model, effort)) => {
                    pick.reason = format!(
                        "{}; '{}' does not fit, moved to tier '{tier}'",
                        pick.reason, pick.model
                    );
                    pick.tier = tier;
                    pick.model = model;
                    pick.effort = effort;
                }
                None if !via_router_model => {
                    pick = Pick {
                        rule: "constraint:kept_requested".into(),
                        tier: "-".into(),
                        model: requested.clone(),
                        effort: None,
                        reason: format!(
                            "{} picked '{}' but no tier fits the request: kept requested",
                            pick.rule, pick.model
                        ),
                    };
                }
                None => {}
            }
        }

        // 5. never above what the client asked for
        if profile.spec.client_model_policy == ClientModelPolicy::DowngradeOnly {
            if let Some(rr) = requested_rank {
                if c.rank(&pick.model) > rr {
                    pick = Pick {
                        rule: "capped:requested".into(),
                        tier: "-".into(),
                        model: requested.clone(),
                        effort: None,
                        reason: format!(
                            "{} picked '{}' (above requested): kept requested",
                            pick.rule, pick.model
                        ),
                    };
                }
            }
        }

        let decision = |p: Pick, note: &str| Decision {
            profile: profile_name.clone(),
            rule: p.rule,
            tier: p.tier,
            model: p.model,
            effort: p.effort,
            reason: format!("{note}{}", p.reason),
        };

        // 6. session
        let Some(raw_key) = f.session_key.as_ref().filter(|_| profile.spec.sticky) else {
            return decision(pick, &note);
        };
        // Same opening message under two profiles = two conversations.
        let key = &format!("{profile_name}|{raw_key}");
        let mut sessions = self.sessions.lock().expect("sessions lock");
        if sessions.len() > 10_000 {
            sessions.retain(|_, s| now.duration_since(s.last_seen) < c.ttl);
        }
        let mut existing = sessions
            .get(key)
            .filter(|s| now.duration_since(s.last_seen) < c.ttl)
            .cloned();
        let in_progress = f.message_count > 1;
        if existing.is_none() && in_progress {
            if let Some(m) = self.history.as_ref().and_then(|h| h.last_model(raw_key)) {
                note.push_str("session restored from log; ");
                existing = Some(SessionState {
                    tier: c.tier_of(&m),
                    model: m,
                    effort: None,
                    last_seen: now,
                });
            }
        }

        let result = match existing {
            Some(s) => {
                // Only an explicit rule can move a session up: falling through
                // to the default tier is not a reason to switch model.
                let escalate = profile.spec.allow_escalation
                    && pick.rule != "default"
                    && c.rank(&pick.model) > c.rank(&s.model);
                if escalate {
                    note.push_str(&format!("session escalated from '{}'; ", s.model));
                    Pick {
                        rule: format!("sticky:escalated:{}", pick.rule),
                        ..pick
                    }
                } else {
                    Pick {
                        rule: "sticky".into(),
                        reason: format!(
                            "session pinned to '{}' (rules said '{}' via {})",
                            s.model, pick.model, pick.rule
                        ),
                        tier: s.tier,
                        model: s.model,
                        effort: s.effort,
                    }
                }
            }
            // A conversation that started before the router saw it: switching
            // now would drop earlier reasoning and rebuild the cache.
            None if in_progress && !via_router_model => Pick {
                rule: "conversation_in_progress".into(),
                tier: "-".into(),
                model: requested.clone(),
                effort: None,
                reason: format!(
                    "conversation already in progress and unknown to the router: kept requested (rules said '{}')",
                    pick.model
                ),
            },
            None => pick,
        };
        if commit {
            sessions.insert(
                key.to_string(),
                SessionState {
                    model: result.model.clone(),
                    tier: result.tier.clone(),
                    effort: result.effort,
                    last_seen: now,
                },
            );
        }
        decision(result, &note)
    }
}

impl Compiled {
    fn pick_by_rules(&self, profile: &Profile, f: &RequestFeatures) -> Pick {
        let (rule, tier_name) = profile
            .rules
            .iter()
            .find(|r| matches(r, f))
            .map(|r| (r.name.clone(), r.tier.clone()))
            .unwrap_or_else(|| ("default".into(), profile.spec.default_tier.clone()));
        let tier = &self.cfg.tiers[&tier_name];
        Pick {
            reason: format!("rule '{rule}' -> tier '{tier_name}'"),
            rule,
            tier: tier_name,
            model: tier.model.clone(),
            effort: tier.effort,
        }
    }

    fn rank(&self, model: &str) -> u8 {
        self.cfg.rank_of(model).unwrap_or(u8::MAX)
    }

    fn tier_of(&self, model: &str) -> String {
        self.cfg
            .tiers
            .iter()
            .find(|(_, t)| t.model == model)
            .map(|(n, _)| n.clone())
            .unwrap_or_else(|| "-".into())
    }

    fn fits(&self, model: &str, f: &RequestFeatures) -> bool {
        let Some(m) = self.cfg.models.get(model) else {
            return true;
        };
        let need = f.est_input_tokens + f.max_tokens.unwrap_or(0);
        need <= m.context_window && (!f.forced_tool_choice || m.forced_tool_choice)
    }

    /// Smallest tier at or above `min_rank` whose model fits the request.
    fn smallest_fitting_tier(
        &self,
        min_rank: u8,
        f: &RequestFeatures,
    ) -> Option<(String, String, Option<Effort>)> {
        let mut tiers: Vec<_> = self
            .cfg
            .tiers
            .iter()
            .filter(|(_, t)| self.rank(&t.model) >= min_rank)
            .collect();
        tiers.sort_by_key(|(_, t)| (self.rank(&t.model), t.effort));
        tiers
            .into_iter()
            .find(|(_, t)| self.fits(&t.model, f))
            .map(|(n, t)| (n.clone(), t.model.clone(), t.effort))
    }
}

fn matches(r: &CompiledRule, f: &RequestFeatures) -> bool {
    let w = &r.when;
    let range =
        |range: &Option<crate::router_config::Range>, v: u64| range.is_none_or(|rg| rg.contains(v));
    let flag = |cond: Option<bool>, v: bool| cond.is_none_or(|c| c == v);
    let re = |re: &Option<regex::Regex>, text: &str| re.as_ref().is_none_or(|re| re.is_match(text));

    range(&w.context_tokens, f.est_input_tokens)
        // A missing max_tokens never satisfies a max_tokens condition.
        && (w.max_tokens.is_none() || f.max_tokens.is_some_and(|v| range(&w.max_tokens, v)))
        && range(&w.message_count, f.message_count as u64)
        && range(&w.user_turns, f.user_turns as u64)
        && range(&w.tool_count, f.tool_count as u64)
        && flag(w.tools, f.tool_count > 0)
        && flag(w.thinking, f.thinking_enabled)
        && flag(w.images, f.has_images)
        && flag(w.in_tool_loop, f.in_tool_loop)
        && re(&r.requested_model, f.model.as_deref().unwrap_or(""))
        && re(&r.last_user_message, &f.texts.last_human)
        && re(&r.system_prompt, &f.texts.system)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::Texts;

    fn engine() -> Engine {
        let cfg = RouterConfig::from_yaml(include_str!("../../../router.example.yaml")).unwrap();
        Engine::new(cfg).unwrap()
    }

    fn feats(model: &str, human: &str) -> RequestFeatures {
        RequestFeatures {
            model: Some(model.into()),
            max_tokens: Some(8000),
            tool_count: 5,
            message_count: 1,
            est_input_tokens: 20_000,
            texts: Texts {
                system: "sys".into(),
                last_human: human.into(),
            },
            ..Default::default()
        }
    }

    #[test]
    fn simple_question_goes_small() {
        let d = engine().decide(&feats(
            "claude-opus-5-5",
            "Spiega cosa fa la funzione parse_config",
        ));
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("domande-semplici", "claude-haiku-5-5")
        );
    }

    #[test]
    fn downgrade_only_never_goes_above_requested() {
        // "architettura" -> large (opus), but the client asked for sonnet.
        let d = engine().decide(&feats("claude-sonnet-5-5", "rivediamo l'architettura"));
        assert_eq!(d.model, "claude-sonnet-5-5");
        assert_eq!(d.rule, "capped:requested");
    }

    #[test]
    fn service_calls_without_tools_go_small() {
        let mut f = feats("claude-sonnet-5", "Generate a title for this conversation");
        f.tool_count = 0;
        f.max_tokens = Some(512);
        let d = engine().decide(&f);
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("chiamata-di-servizio", "claude-haiku-5-5")
        );
    }

    #[test]
    fn unknown_model_is_kept() {
        let d = engine().decide(&feats("some-other-model", "spiega"));
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("unknown_model", "some-other-model")
        );
    }

    #[test]
    fn router_model_selects_profile_and_ignores_cap() {
        let d = engine().decide(&feats("router/risparmio", "rivediamo il design"));
        assert_eq!(d.profile, "risparmio");
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("debug-o-design", "claude-sonnet-5-5")
        );
        let q = engine().decide(&feats("router/qualita", "ciao"));
        assert_eq!(
            (q.profile.as_str(), q.model.as_str()),
            ("qualita", "claude-opus-5-5")
        );
    }

    #[test]
    fn tier_effort_is_part_of_the_decision() {
        let d = engine().decide(&feats("claude-opus-5-5", "c'è un bug nel parser"));
        assert_eq!(d.tier, "medium_think");
        assert_eq!(d.effort, Some(Effort::High));
    }

    #[test]
    fn huge_context_goes_large_and_no_fit_keeps_requested() {
        let mut f = feats("router/risparmio", "ciao");
        f.est_input_tokens = 180_000;
        assert_eq!(engine().decide(&f).model, "claude-opus-5-5");

        // Beyond every context window: a concrete requested model is kept.
        let mut g = feats("claude-opus-5-5", "ciao");
        g.est_input_tokens = 2_000_000;
        let d = engine().decide(&g);
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("constraint:kept_requested", "claude-opus-5-5")
        );
    }

    #[test]
    fn forced_tool_use_avoids_models_that_reject_it() {
        // Every 5.5 model in the example rejects forced tool use: keep requested.
        let mut f = feats("claude-sonnet-5", "Generate a title");
        f.tool_count = 1;
        f.forced_tool_choice = true;
        let d = engine().decide(&f);
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("constraint:kept_requested", "claude-sonnet-5")
        );
    }

    #[test]
    fn sticky_pins_session_and_escalates_only_upward() {
        let e = engine();
        let mut f = feats("router/risparmio", "spiega questo file");
        f.session_key = Some("s1".into());
        let first = e.decide(&f);
        assert_eq!(first.model, "claude-haiku-5-5");

        // Same session, a debug request: escalation to sonnet allowed.
        f.message_count = 3;
        f.texts.last_human = "c'è un bug nel parser".into();
        let second = e.decide(&f);
        assert_eq!(second.model, "claude-sonnet-5-5");
        assert!(
            second.rule.starts_with("sticky:escalated"),
            "{}",
            second.rule
        );

        // A simple question later: stays on sonnet, never goes back down.
        f.message_count = 5;
        f.texts.last_human = "ok grazie".into();
        let third = e.decide(&f);
        assert_eq!(
            (third.rule.as_str(), third.model.as_str()),
            ("sticky", "claude-sonnet-5-5")
        );
    }

    #[test]
    fn sticky_session_expires_after_ttl() {
        let e = engine();
        let mut f = feats("router/risparmio", "c'è un bug");
        f.session_key = Some("s2".into());
        let t0 = Instant::now();
        assert_eq!(e.decide_at(&f, t0, true).model, "claude-sonnet-5-5");
        f.texts.last_human = "ciao".into();
        let later = t0 + Duration::from_secs(121 * 60);
        assert_eq!(e.decide_at(&f, later, true).model, "claude-haiku-5-5");
    }

    #[test]
    fn unknown_conversation_in_progress_keeps_requested() {
        let mut f = feats("claude-opus-5-5", "spiega questo file");
        f.session_key = Some("s3".into());
        f.message_count = 7;
        let d = engine().decide(&f);
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("conversation_in_progress", "claude-opus-5-5")
        );
    }

    struct FixedHistory(&'static str);
    impl SessionHistory for FixedHistory {
        fn last_model(&self, _: &str) -> Option<String> {
            Some(self.0.to_string())
        }
    }

    #[test]
    fn session_is_restored_from_history_after_restart() {
        let e = engine().with_history(Box::new(FixedHistory("claude-haiku-5-5")));
        let mut f = feats("claude-opus-5-5", "ok, continua");
        f.session_key = Some("s4".into());
        f.message_count = 9;
        let d = e.decide(&f);
        assert_eq!(
            (d.rule.as_str(), d.model.as_str()),
            ("sticky", "claude-haiku-5-5")
        );
        assert!(d.reason.contains("restored"), "{}", d.reason);
    }

    #[test]
    fn reload_applies_new_rules_and_keeps_sessions() {
        let e = engine();
        let mut f = feats("router/risparmio", "spiega questo");
        f.session_key = Some("r1".into());
        assert_eq!(e.decide(&f).model, "claude-haiku-5-5");

        // New config: risparmio now defaults to sonnet and has no rules.
        let yaml = include_str!("../../../router.example.yaml").replace(
            "  risparmio:\n    client_model_policy: override\n    sticky: true\n    allow_escalation: true\n    default_tier: small",
            "  risparmio:\n    client_model_policy: override\n    sticky: true\n    allow_escalation: true\n    default_tier: medium",
        );
        assert_ne!(
            yaml,
            include_str!("../../../router.example.yaml"),
            "replacement must apply"
        );
        e.reload(RouterConfig::from_yaml(&yaml).unwrap()).unwrap();
        assert_eq!(e.config().profiles["risparmio"].default_tier, "medium");

        // The running conversation keeps its model...
        f.message_count = 3;
        assert_eq!(e.decide(&f).model, "claude-haiku-5-5");
        // ...a new one follows the new config.
        let mut g = feats("router/risparmio", "ciao");
        g.session_key = Some("r2".into());
        assert_eq!(e.decide(&g).model, "claude-sonnet-5-5");
    }

    #[test]
    fn peek_does_not_record_the_session() {
        let e = engine();
        let mut f = feats("router/risparmio", "c'è un bug");
        f.session_key = Some("s5".into());
        assert_eq!(e.peek(&f).model, "claude-sonnet-5-5");
        // Had peek committed, this would be pinned to sonnet.
        f.texts.last_human = "spiega".into();
        assert_eq!(e.decide(&f).model, "claude-haiku-5-5");
    }
}
