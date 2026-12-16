//! Cheap, local feature extraction from an Anthropic Messages request body.
//! Nothing here calls an LLM; these are the signals the rule engine uses.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Rough chars-per-token ratio used for estimates. Good enough to bucket
/// requests; real counts come from the response `usage`.
const CHARS_PER_TOKEN: usize = 4;

/// Texts used by routing rules. Never serialized and never stored.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Texts {
    pub system: String,
    /// Text typed by the human in the most recent user message that has any
    /// (tool results excluded: in an agent loop the last user message is
    /// usually a tool result, not an instruction).
    pub last_human: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
// `default`: rows logged by older versions lack newer fields.
#[serde(default)]
pub struct RequestFeatures {
    pub model: Option<String>,
    pub stream: bool,
    pub max_tokens: Option<u64>,
    pub message_count: usize,
    pub user_turns: usize,
    pub tool_count: usize,
    pub has_tool_results: bool,
    /// The last message is a tool result: the agent is mid-loop.
    pub in_tool_loop: bool,
    pub has_images: bool,
    pub has_documents: bool,
    pub has_cache_control: bool,
    pub thinking_enabled: bool,
    /// `thinking.type` as sent by the client, if any.
    pub thinking_type: Option<String>,
    pub thinking_budget: Option<u64>,
    /// `tool_choice` of type `any` or `tool`.
    pub forced_tool_choice: bool,
    /// The request sets `temperature`, `top_p` or `top_k`.
    pub has_sampling_params: bool,
    /// `output_config.effort` as sent by the client, if any.
    pub effort: Option<String>,
    pub system_chars: usize,
    pub est_input_tokens: u64,
    pub last_human_chars: usize,
    /// sha256 (16 hex) of the system prompt.
    pub system_hash: Option<String>,
    /// sha256 (16 hex) of system prompt + first user message: key for sticky sessions.
    pub session_key: Option<String>,
    /// sha256 (16 hex) of `metadata.user_id`, if the client sends it.
    pub client_user_hash: Option<String>,
    /// Text of the last human message; only kept when prompt logging is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_user_text: Option<String>,
    #[serde(skip)]
    pub texts: Texts,
}

/// Removes `<system-reminder>…</system-reminder>` sections that some clients
/// (e.g. Claude Code) inject into user messages: they are not the human's
/// words and would trigger keyword rules by accident.
pub fn strip_injected(text: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        match rest[start..].find(CLOSE) {
            Some(end) => rest = &rest[start + end + CLOSE.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

pub fn short_hash(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    hex::encode(&digest[..8])
}

#[derive(Default)]
struct ContentAcc {
    /// Human-authored text blocks.
    text: String,
    /// Text inside tool results.
    tool_text: String,
    other_chars: usize,
    images: bool,
    documents: bool,
    tool_results: bool,
    cache_control: bool,
}

impl ContentAcc {
    fn chars(&self) -> usize {
        self.text.len() + self.tool_text.len() + self.other_chars
    }
}

/// Walks a `content` field (string or array of blocks).
fn walk_content(content: &Value, acc: &mut ContentAcc, inside_tool_result: bool) {
    let push = |acc: &mut ContentAcc, s: &str| {
        let target = if inside_tool_result {
            &mut acc.tool_text
        } else {
            &mut acc.text
        };
        if !target.is_empty() {
            target.push('\n');
        }
        target.push_str(s);
    };
    match content {
        Value::String(s) => push(acc, s),
        Value::Array(blocks) => {
            for b in blocks {
                if b.get("cache_control").is_some() {
                    acc.cache_control = true;
                }
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            push(acc, t);
                        }
                    }
                    Some("image") => acc.images = true,
                    Some("document") => acc.documents = true,
                    Some("tool_result") => {
                        acc.tool_results = true;
                        if let Some(c) = b.get("content") {
                            walk_content(c, acc, true);
                        }
                    }
                    Some("tool_use") => {
                        if let Some(i) = b.get("input") {
                            acc.other_chars += i.to_string().len();
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                            acc.other_chars += t.len();
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Extracts features from a parsed `/v1/messages` (or count_tokens) body.
pub fn extract(body: &Value, keep_prompt_text: bool) -> RequestFeatures {
    let mut f = RequestFeatures {
        model: body.get("model").and_then(Value::as_str).map(str::to_owned),
        stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        max_tokens: body.get("max_tokens").and_then(Value::as_u64),
        ..Default::default()
    };

    let mut system = ContentAcc::default();
    if let Some(s) = body.get("system") {
        walk_content(s, &mut system, false);
    }
    f.system_chars = system.chars();
    if !system.text.is_empty() {
        f.system_hash = Some(short_hash(&system.text));
    }

    let mut tools_chars = 0usize;
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        f.tool_count = tools.len();
        tools_chars = tools.iter().map(|t| t.to_string().len()).sum();
        if tools.iter().any(|t| t.get("cache_control").is_some()) {
            f.has_cache_control = true;
        }
    }

    if let Some(t) = body.get("thinking") {
        let kind = t.get("type").and_then(Value::as_str).unwrap_or("");
        f.thinking_enabled = !kind.is_empty() && kind != "disabled";
        f.thinking_type = (!kind.is_empty()).then(|| kind.to_string());
        f.thinking_budget = t.get("budget_tokens").and_then(Value::as_u64);
    }
    f.forced_tool_choice = matches!(
        body.get("tool_choice")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str),
        Some("any") | Some("tool")
    );
    f.has_sampling_params = ["temperature", "top_p", "top_k"]
        .iter()
        .any(|k| body.get(*k).is_some());
    f.effort = body
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut total_chars = system.chars() + tools_chars;
    let mut first_user_text: Option<String> = None;
    let mut last_human = String::new();
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        f.message_count = msgs.len();
        for (i, m) in msgs.iter().enumerate() {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            let mut acc = ContentAcc::default();
            if let Some(c) = m.get("content") {
                walk_content(c, &mut acc, false);
            }
            total_chars += acc.chars();
            f.has_images |= acc.images;
            f.has_documents |= acc.documents;
            f.has_tool_results |= acc.tool_results;
            f.has_cache_control |= acc.cache_control;
            if role == "user" {
                f.user_turns += 1;
                if first_user_text.is_none() {
                    first_user_text = Some(acc.text.clone());
                }
                let human = strip_injected(&acc.text);
                if !human.is_empty() {
                    last_human = human;
                }
                if i == msgs.len() - 1 {
                    f.in_tool_loop = acc.tool_results;
                }
            }
        }
    }
    f.has_cache_control |= system.cache_control;
    f.est_input_tokens = (total_chars / CHARS_PER_TOKEN) as u64;
    f.last_human_chars = last_human.len();
    if keep_prompt_text && !last_human.is_empty() {
        f.last_user_text = Some(last_human.clone());
    }

    if !system.text.is_empty() || first_user_text.is_some() {
        let key = format!(
            "{}\u{1f}{}",
            system.text,
            first_user_text.as_deref().unwrap_or("")
        );
        f.session_key = Some(short_hash(&key));
    }

    f.client_user_hash = body
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str)
        .map(short_hash);

    f.texts = Texts {
        system: system.text,
        last_human,
    };
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent_body() -> Value {
        json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 4096,
            "stream": true,
            "system": [{"type": "text", "text": "You are a coding agent.", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "read_file", "input_schema": {"type": "object"}}],
            "thinking": {"type": "enabled", "budget_tokens": 8000},
            "metadata": {"user_id": "user_abc_session_123"},
            "messages": [
                {"role": "user", "content": "Fix the bug in parser.rs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "parser.rs"}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "fn parse() { /* architecture */ }"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]}
            ]
        })
    }

    #[test]
    fn extracts_core_features() {
        let f = extract(&agent_body(), true);
        assert_eq!(f.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(f.stream);
        assert_eq!(f.max_tokens, Some(4096));
        assert_eq!(f.message_count, 3);
        assert_eq!(f.user_turns, 2);
        assert_eq!(f.tool_count, 1);
        assert!(f.has_tool_results);
        assert!(f.in_tool_loop);
        assert!(f.has_images);
        assert!(f.has_cache_control);
        assert!(f.thinking_enabled);
        assert_eq!(f.thinking_budget, Some(8000));
        assert_eq!(f.thinking_type.as_deref(), Some("enabled"));
        assert!(!f.forced_tool_choice);
        assert!(!f.has_sampling_params);
        assert!(f.system_hash.is_some());
        assert!(f.session_key.is_some());
        assert!(f.client_user_hash.is_some());
        assert!(f.est_input_tokens > 0);
    }

    #[test]
    fn last_human_text_skips_tool_results() {
        let f = extract(&agent_body(), true);
        // The tool output mentions "architecture", but the human asked to fix a bug.
        assert_eq!(f.texts.last_human, "Fix the bug in parser.rs");
        assert_eq!(
            f.last_user_text.as_deref(),
            Some("Fix the bug in parser.rs")
        );
        assert_eq!(f.texts.system, "You are a coding agent.");
        assert!(extract(&agent_body(), false).last_user_text.is_none());
    }

    #[test]
    fn injected_reminders_are_not_human_text() {
        let body = json!({"messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "<system-reminder>Consider the architecture and design docs.</system-reminder>"},
                {"type": "text", "text": "rinomina la variabile x"}
            ]},
            {"role": "assistant", "content": "fatto"},
            {"role": "user", "content": "<system-reminder>only a reminder, design</system-reminder>"}
        ]});
        // The last user message holds only a reminder: the previous human text is used.
        assert_eq!(
            extract(&body, false).texts.last_human,
            "rinomina la variabile x"
        );
        assert_eq!(
            strip_injected("a <system-reminder>x</system-reminder> b"),
            "a  b"
        );
        assert_eq!(strip_injected("a <system-reminder>unterminated"), "a");
    }

    #[test]
    fn detects_forced_tools_sampling_and_effort() {
        let body = json!({
            "tool_choice": {"type": "tool", "name": "x"},
            "temperature": 0.2,
            "output_config": {"effort": "low"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let f = extract(&body, false);
        assert!(f.forced_tool_choice);
        assert!(f.has_sampling_params);
        assert_eq!(f.effort.as_deref(), Some("low"));
        let auto = json!({"tool_choice": {"type": "auto"}, "messages": []});
        assert!(!extract(&auto, false).forced_tool_choice);
    }

    #[test]
    fn session_key_is_stable_across_turns() {
        let turn1 = json!({"system": "S", "messages": [{"role": "user", "content": "hello"}]});
        let turn2 = json!({"system": "S", "messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "hi"},
            {"role": "user", "content": "next"}
        ]});
        let (a, b) = (extract(&turn1, false), extract(&turn2, false));
        assert_eq!(a.session_key, b.session_key);
        assert!(!b.in_tool_loop);
        assert_eq!(b.texts.last_human, "next");
    }
}
