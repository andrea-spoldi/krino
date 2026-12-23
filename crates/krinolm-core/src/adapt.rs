//! Rewrites a Messages request for the model the router picked.
//!
//! Only the fields that the target model would reject, or that the routing
//! decision sets, are touched; everything else (including unknown fields and
//! key order, thanks to serde_json's `preserve_order`) is kept as received.

use serde_json::{Map, Value};

use crate::router_config::{Effort, ModelSpec, ThinkingMode};

/// The rewritten body and a short description of every change made.
#[derive(Debug, Clone, PartialEq)]
pub struct Rewritten {
    pub body: Vec<u8>,
    pub changes: Vec<String>,
}

const SAMPLING: [&str; 3] = ["temperature", "top_p", "top_k"];

/// Rewrites `original` for `target_model`.
///
/// `spec` is the target's catalog entry (None for a model outside the
/// catalog: only the model name changes). `effort` comes from the tier.
pub fn rewrite(
    original: &[u8],
    target_model: &str,
    spec: Option<&ModelSpec>,
    effort: Option<Effort>,
) -> anyhow::Result<Rewritten> {
    let mut v: Value = serde_json::from_slice(original)?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("request body is not a JSON object"))?;
    let mut changes = Vec::new();

    let old_model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // A model served by another provider is sent under the provider's id.
    let wire_model = spec
        .and_then(|s| s.upstream_model.as_deref())
        .unwrap_or(target_model);
    if old_model != wire_model {
        obj.insert("model".into(), Value::String(wire_model.into()));
        changes.push(format!("model:{old_model}->{wire_model}"));
    }

    if let Some(spec) = spec {
        clamp_max_tokens(obj, spec, &mut changes);
        adapt_thinking(obj, spec, &mut changes);
        if !spec.sampling_params {
            for k in SAMPLING {
                if obj.remove(k).is_some() {
                    changes.push(format!("removed:{k}"));
                }
            }
        }
    }

    if let Some(e) = effort {
        set_effort(obj, e, &mut changes);
    }
    cap_effort_without_thinking(obj, &mut changes);

    Ok(Rewritten {
        body: serde_json::to_vec(&v)?,
        changes,
    })
}

fn clamp_max_tokens(obj: &mut Map<String, Value>, spec: &ModelSpec, changes: &mut Vec<String>) {
    if let Some(mt) = obj.get("max_tokens").and_then(Value::as_u64) {
        if mt > spec.max_output {
            obj.insert("max_tokens".into(), Value::from(spec.max_output));
            changes.push(format!("max_tokens:{mt}->{}", spec.max_output));
        }
    }
}

/// Maps a thinking mode the target rejects to the closest one it accepts.
fn adapt_thinking(obj: &mut Map<String, Value>, spec: &ModelSpec, changes: &mut Vec<String>) {
    let Some(mode) = obj
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .and_then(ThinkingMode::parse)
    else {
        return;
    };
    if spec.thinking_modes.contains(&mode) {
        return;
    }
    let accepts = |m: ThinkingMode| spec.thinking_modes.contains(&m);
    // "Less thinking" requests map to the other "less thinking" mode when
    // available; everything else falls back to the model default (no field).
    let replacement = match mode {
        ThinkingMode::Disabled if accepts(ThinkingMode::BetweenTools) => {
            Some(ThinkingMode::BetweenTools)
        }
        ThinkingMode::BetweenTools if accepts(ThinkingMode::Disabled) => {
            Some(ThinkingMode::Disabled)
        }
        _ => None,
    };
    match replacement {
        Some(r) => {
            // `display` and `budget_tokens` are invalid with disabled/between_tools.
            let mut t = Map::new();
            t.insert("type".into(), Value::String(r.as_str().into()));
            obj.insert("thinking".into(), Value::Object(t));
            changes.push(format!("thinking:{}->{}", mode.as_str(), r.as_str()));
        }
        None => {
            obj.remove("thinking");
            changes.push(format!("thinking:{}->default", mode.as_str()));
        }
    }
}

fn set_effort(obj: &mut Map<String, Value>, e: Effort, changes: &mut Vec<String>) {
    let oc = obj
        .entry("output_config")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(oc) = oc.as_object_mut() else { return };
    let old = oc.get("effort").and_then(Value::as_str).map(str::to_owned);
    if old.as_deref() != Some(e.as_str()) {
        oc.insert("effort".into(), Value::String(e.as_str().into()));
        changes.push(format!(
            "effort:{}->{}",
            old.as_deref().unwrap_or("default"),
            e.as_str()
        ));
    }
}

/// `disabled` / `between_tools` thinking only work at effort `high` or below.
fn cap_effort_without_thinking(obj: &mut Map<String, Value>, changes: &mut Vec<String>) {
    let low_thinking = matches!(
        obj.get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str),
        Some("disabled") | Some("between_tools")
    );
    if !low_thinking {
        return;
    }
    if let Some(oc) = obj.get_mut("output_config").and_then(Value::as_object_mut) {
        if let Some(e @ ("xhigh" | "max")) = oc.get("effort").and_then(Value::as_str) {
            let e = e.to_string();
            oc.insert("effort".into(), Value::String("high".into()));
            changes.push(format!("effort:{e}->high"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router_config::RouterConfig;
    use serde_json::json;

    fn cfg() -> RouterConfig {
        RouterConfig::from_yaml(include_str!("../../../router.example.yaml")).unwrap()
    }

    fn run(body: Value, model: &str, effort: Option<Effort>) -> (Value, Vec<String>) {
        let c = cfg();
        let raw = serde_json::to_vec(&body).unwrap();
        let r = rewrite(&raw, model, c.models.get(model), effort).unwrap();
        (serde_json::from_slice(&r.body).unwrap(), r.changes)
    }

    #[test]
    fn only_model_changes_when_nothing_else_is_needed() {
        let body = json!({"model": "claude-opus-5-5", "max_tokens": 1000, "zzz_future": {"a": 1},
                          "messages": [{"role": "user", "content": "hi"}]});
        let c = cfg();
        let raw = serde_json::to_vec(&body).unwrap();
        let r = rewrite(
            &raw,
            "claude-haiku-5-5",
            c.models.get("claude-haiku-5-5"),
            None,
        )
        .unwrap();
        assert_eq!(r.changes, vec!["model:claude-opus-5-5->claude-haiku-5-5"]);
        // Same bytes except the model: key order and unknown fields preserved.
        let expected = String::from_utf8(raw)
            .unwrap()
            .replace("claude-opus-5-5", "claude-haiku-5-5");
        assert_eq!(String::from_utf8(r.body).unwrap(), expected);
    }

    #[test]
    fn thinking_modes_are_mapped_per_target() {
        let disabled =
            json!({"model": "claude-sonnet-5", "thinking": {"type": "disabled"}, "messages": []});
        // Sonnet 5.5 rejects disabled but accepts between_tools.
        let (v, ch) = run(disabled.clone(), "claude-sonnet-5-5", None);
        assert_eq!(v["thinking"], json!({"type": "between_tools"}));
        assert!(ch.contains(&"thinking:disabled->between_tools".to_string()));
        // Haiku 5.5 accepts disabled: untouched.
        let (v, _) = run(disabled.clone(), "claude-haiku-5-5", None);
        assert_eq!(v["thinking"], json!({"type": "disabled"}));
        // Opus 5.5 only accepts adaptive: field removed.
        let (v, ch) = run(disabled, "claude-opus-5-5", None);
        assert!(v.get("thinking").is_none());
        assert!(ch.contains(&"thinking:disabled->default".to_string()));

        let budget = json!({"model": "x", "thinking": {"type": "enabled", "budget_tokens": 8000, "display": "summarized"}, "messages": []});
        let (v, _) = run(budget, "claude-haiku-5-5", None);
        assert!(
            v.get("thinking").is_none(),
            "budget_tokens is rejected by 5-series models"
        );

        let between = json!({"model": "claude-sonnet-5-5", "thinking": {"type": "between_tools"}, "messages": []});
        let (v, _) = run(between, "claude-haiku-5-5", None);
        assert_eq!(v["thinking"], json!({"type": "disabled"}));
    }

    #[test]
    fn sampling_params_removed_and_max_tokens_clamped() {
        let body = json!({"model": "x", "max_tokens": 200000, "temperature": 0.3, "top_k": 5, "messages": []});
        let (v, ch) = run(body, "claude-sonnet-5-5", None);
        assert!(v.get("temperature").is_none() && v.get("top_k").is_none());
        assert_eq!(v["max_tokens"], 128000);
        assert!(ch.contains(&"max_tokens:200000->128000".to_string()));
    }

    #[test]
    fn tier_effort_is_set_and_capped_when_thinking_is_off() {
        let body = json!({"model": "x", "output_config": {"format": "keep-me"}, "messages": []});
        let (v, _) = run(body, "claude-opus-5-5", Some(Effort::High));
        assert_eq!(
            v["output_config"],
            json!({"format": "keep-me", "effort": "high"})
        );

        let off = json!({"model": "x", "thinking": {"type": "disabled"}, "messages": []});
        let (v, ch) = run(off, "claude-haiku-5-5", Some(Effort::Max));
        assert_eq!(v["output_config"]["effort"], "high");
        assert!(ch.contains(&"effort:max->high".to_string()));
    }

    #[test]
    fn model_outside_catalog_only_gets_renamed() {
        let body = json!({"model": "claude-opus-5-5", "temperature": 0.5, "messages": []});
        let raw = serde_json::to_vec(&body).unwrap();
        let r = rewrite(&raw, "claude-sonnet-5", None, None).unwrap();
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(v["temperature"], 0.5);
        assert_eq!(v["model"], "claude-sonnet-5");
    }
}
