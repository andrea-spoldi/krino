//! Rule engine: turns request features into a routing decision.
//!
//! Order of evaluation:
//! 1. profile: `router/<name>` in the model field, else `default_profile`
//! 2. client model policy (honor / override / downgrade_only)
//! 3. rules, first match wins, else the profile's default tier
//! 4. constraints: context window and thinking support
//! 5. downgrade_only cap: never above the requested model
//! 6. sticky session: keep the session's model; optionally escalate upward

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::features::RequestFeatures;
use crate::router_config::{ClientModelPolicy, CompiledRule, ProfileSpec, RouterConfig};

pub const ROUTER_PREFIX: &str = "router/";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Decision {
    pub profile: String,
    /// Rule name, or a reserved reason: default, policy:honor, unknown_model,
    /// sticky, sticky:escalated, capped:requested.
    pub rule: String,
    /// Tier name, or "-" when the requested model is kept as is.
    pub tier: String,
    pub model: String,
    pub thinking_budget: Option<u64>,
    /// Human-readable explanation, for logs.
    pub reason: String,
}

struct Profile {
    spec: ProfileSpec,
    rules: Vec<CompiledRule>,
}

#[derive(Debug, Clone)]
struct SessionState {
    model: String,
    tier: String,
    thinking_budget: Option<u64>,
    last_seen: Instant,
}

pub struct Engine {
    cfg: RouterConfig,
    profiles: HashMap<String, Profile>,
    sessions: Mutex<HashMap<String, SessionState>>,
    ttl: Duration,
}

/// What the rules picked before session handling.
struct Pick {
    rule: String,
    tier: String,
    model: String,
    thinking_budget: Option<u64>,
    reason: String,
}

impl Engine {
    pub fn new(cfg: RouterConfig) -> anyhow::Result<Self> {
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
            cfg,
            profiles,
            sessions: Mutex::new(HashMap::new()),
            ttl,
        })
    }

    pub fn config(&self) -> &RouterConfig {
        &self.cfg
    }

    pub fn decide(&self, f: &RequestFeatures) -> Decision {
        self.decide_at(f, Instant::now())
    }

    fn decide_at(&self, f: &RequestFeatures, now: Instant) -> Decision {
        let requested = f.model.clone().unwrap_or_default();
        let (profile_name, via_router_model, mut note) = match requested.strip_prefix(ROUTER_PREFIX)
        {
            Some(p) if self.profiles.contains_key(p) => (p.to_string(), true, String::new()),
            Some(p) => (
                self.cfg.default_profile.clone(),
                true,
                format!("unknown profile '{p}', using default; "),
            ),
            None => (self.cfg.default_profile.clone(), false, String::new()),
        };
        let profile = &self.profiles[&profile_name];
        let requested_rank = if via_router_model {
            None
        } else {
            self.cfg.rank_of(&requested)
        };

        let keep = |rule: &str, reason: String| Decision {
            profile: profile_name.clone(),
            rule: rule.to_string(),
            tier: "-".to_string(),
            model: requested.clone(),
            thinking_budget: None,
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
        let mut pick = self.pick_by_rules(profile, f);

        // 4. constraints
        if !self.fits(&pick.model, pick.thinking_budget, f) {
            if let Some((tier, model, tb)) = self.smallest_fitting_tier(self.rank(&pick.model), f) {
                pick.reason = format!(
                    "{}; '{}' does not fit, moved to tier '{tier}'",
                    pick.reason, pick.model
                );
                pick.tier = tier;
                pick.model = model;
                pick.thinking_budget = tb;
            }
        }

        // 5. never above what the client asked for
        if profile.spec.client_model_policy == ClientModelPolicy::DowngradeOnly {
            if let Some(rr) = requested_rank {
                if self.rank(&pick.model) > rr {
                    pick = Pick {
                        rule: "capped:requested".into(),
                        tier: "-".into(),
                        model: requested.clone(),
                        thinking_budget: None,
                        reason: format!(
                            "{} picked '{}' (above requested): kept requested",
                            pick.rule, pick.model
                        ),
                    };
                }
            }
        }

        // 6. sticky session
        let decision = |p: Pick, note: &str| Decision {
            profile: profile_name.clone(),
            rule: p.rule,
            tier: p.tier,
            model: p.model,
            thinking_budget: p.thinking_budget,
            reason: format!("{note}{}", p.reason),
        };
        let Some(key) = f.session_key.as_ref().filter(|_| profile.spec.sticky) else {
            return decision(pick, &note);
        };
        let mut sessions = self.sessions.lock().expect("sessions lock");
        if sessions.len() > 10_000 {
            sessions.retain(|_, s| now.duration_since(s.last_seen) < self.ttl);
        }
        let existing = sessions
            .get(key)
            .filter(|s| now.duration_since(s.last_seen) < self.ttl)
            .cloned();
        let result = match existing {
            None => pick,
            Some(s) => {
                let escalate =
                    profile.spec.allow_escalation && self.rank(&pick.model) > self.rank(&s.model);
                if escalate {
                    note.push_str(&format!("session escalated from '{}'; ", s.model));
                    Pick {
                        rule: format!("sticky:escalated:{}", pick.rule),
                        ..pick
                    }
                } else {
                    Pick {
                        rule: "sticky".into(),
                        tier: s.tier.clone(),
                        model: s.model.clone(),
                        thinking_budget: s.thinking_budget,
                        reason: format!(
                            "session pinned to '{}' (rules said '{}' via {})",
                            s.model, pick.model, pick.rule
                        ),
                    }
                }
            }
        };
        sessions.insert(
            key.clone(),
            SessionState {
                model: result.model.clone(),
                tier: result.tier.clone(),
                thinking_budget: result.thinking_budget,
                last_seen: now,
            },
        );
        decision(result, &note)
    }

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
            thinking_budget: tier.thinking_budget,
        }
    }

    fn rank(&self, model: &str) -> u8 {
        self.cfg.rank_of(model).unwrap_or(u8::MAX)
    }

    fn fits(&self, model: &str, thinking_budget: Option<u64>, f: &RequestFeatures) -> bool {
        let Some(m) = self.cfg.models.get(model) else {
            return true;
        };
        let need = f.est_input_tokens + f.max_tokens.unwrap_or(0);
        let thinking_ok = m.thinking || (!f.thinking_enabled && thinking_budget.is_none());
        need <= m.context_window && thinking_ok
    }

    /// Smallest tier at or above `min_rank` whose model fits the request.
    fn smallest_fitting_tier(
        &self,
        min_rank: u8,
        f: &RequestFeatures,
    ) -> Option<(String, String, Option<u64>)> {
        let mut tiers: Vec<_> = self
            .cfg
            .tiers
            .iter()
            .filter(|(_, t)| self.rank(&t.model) >= min_rank)
            .collect();
        tiers.sort_by_key(|(_, t)| (self.rank(&t.model), t.thinking_budget.unwrap_or(0)));
        tiers
            .into_iter()
            .find(|(_, t)| self.fits(&t.model, t.thinking_budget, f))
            .map(|(n, t)| (n.clone(), t.model.clone(), t.thinking_budget))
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
    fn huge_context_goes_large_and_constraints_move_up() {
        let mut f = feats("router/risparmio", "ciao");
        f.est_input_tokens = 180_000;
        assert_eq!(engine().decide(&f).model, "claude-opus-5-5");

        // Over the context window of every model: nothing fits, the rule's pick stays.
        f.est_input_tokens = 500_000;
        assert_eq!(engine().decide(&f).rule, "contesto-enorme");
    }

    #[test]
    fn sticky_pins_session_and_escalates_only_upward() {
        let e = engine();
        let mut f = feats("router/risparmio", "spiega questo file");
        f.session_key = Some("s1".into());
        let first = e.decide(&f);
        assert_eq!(first.model, "claude-haiku-5-5");

        // Same session, a debug request: escalation to sonnet allowed.
        f.texts.last_human = "c'è un bug nel parser".into();
        let second = e.decide(&f);
        assert_eq!(second.model, "claude-sonnet-5-5");
        assert!(
            second.rule.starts_with("sticky:escalated"),
            "{}",
            second.rule
        );

        // A simple question later: stays on sonnet, never goes back down.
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
        assert_eq!(e.decide_at(&f, t0).model, "claude-sonnet-5-5");
        f.texts.last_human = "ciao".into();
        let later = t0 + Duration::from_secs(121 * 60);
        assert_eq!(e.decide_at(&f, later).model, "claude-haiku-5-5");
    }
}
