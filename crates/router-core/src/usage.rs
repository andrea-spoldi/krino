//! Extracts usage from Anthropic responses without altering them.
//!
//! - Streaming (`text/event-stream`): an incremental SSE parser that is fed
//!   the same chunks forwarded to the client.
//! - Non-streaming (JSON): the body is copied (up to a cap) and parsed at the end.

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Usage {
    pub message_id: Option<String>,
    pub response_model: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub stop_reason: Option<String>,
    pub error_type: Option<String>,
    pub error_message: Option<String>,
}

impl Usage {
    /// Merges a `usage` object. Later values override earlier ones, which is
    /// correct for Anthropic streams (message_delta carries cumulative counts).
    fn merge_usage(&mut self, u: &Value) {
        let get = |k: &str| u.get(k).and_then(Value::as_u64);
        if let Some(v) = get("input_tokens") {
            self.input_tokens = Some(v);
        }
        if let Some(v) = get("output_tokens") {
            self.output_tokens = Some(v);
        }
        if let Some(v) = get("cache_creation_input_tokens") {
            self.cache_creation_input_tokens = Some(v);
        }
        if let Some(v) = get("cache_read_input_tokens") {
            self.cache_read_input_tokens = Some(v);
        }
    }

    fn merge_error(&mut self, e: &Value) {
        self.error_type = e.get("type").and_then(Value::as_str).map(str::to_owned);
        self.error_message = e
            .get("message")
            .and_then(Value::as_str)
            .map(|m| m.chars().take(500).collect());
    }

    /// Applies one parsed SSE `data:` payload.
    fn apply_event(&mut self, ev: &Value) {
        match ev.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(msg) = ev.get("message") {
                    self.message_id = msg.get("id").and_then(Value::as_str).map(str::to_owned);
                    self.response_model =
                        msg.get("model").and_then(Value::as_str).map(str::to_owned);
                    if let Some(u) = msg.get("usage") {
                        self.merge_usage(u);
                    }
                }
            }
            Some("message_delta") => {
                if let Some(sr) = ev
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(sr.to_owned());
                }
                if let Some(u) = ev.get("usage") {
                    self.merge_usage(u);
                }
            }
            Some("error") => {
                if let Some(e) = ev.get("error") {
                    self.merge_error(e);
                }
            }
            _ => {}
        }
    }

    /// Parses a complete non-streaming JSON body (message, error or count_tokens).
    pub fn from_json_body(body: &[u8]) -> Usage {
        let mut u = Usage::default();
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return u;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("error") => {
                if let Some(e) = v.get("error") {
                    u.merge_error(e);
                }
            }
            _ => {
                u.message_id = v.get("id").and_then(Value::as_str).map(str::to_owned);
                u.response_model = v.get("model").and_then(Value::as_str).map(str::to_owned);
                u.stop_reason = v
                    .get("stop_reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(us) = v.get("usage") {
                    u.merge_usage(us);
                }
                // count_tokens returns { "input_tokens": N } at top level.
                if u.input_tokens.is_none() {
                    u.input_tokens = v.get("input_tokens").and_then(Value::as_u64);
                }
            }
        }
        u
    }
}

/// Incremental SSE parser. Feed it raw chunks in order; it handles events and
/// lines split across chunk boundaries and both `\n` and `\r\n` endings.
#[derive(Debug, Default)]
pub struct SseUsageParser {
    buf: Vec<u8>,
    data: String,
    pub usage: Usage,
    pub events_seen: u64,
}

impl SseUsageParser {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop(); // '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.handle_line(&String::from_utf8_lossy(&line));
        }
    }

    fn handle_line(&mut self, line: &str) {
        if line.is_empty() {
            self.dispatch();
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
        // `event:`, `id:`, comments: the JSON `type` field is enough for us.
    }

    fn dispatch(&mut self) {
        if self.data.is_empty() {
            return;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&self.data) {
            self.events_seen += 1;
            self.usage.apply_event(&v);
        }
        self.data.clear();
    }

    /// Flushes a trailing event not terminated by a blank line.
    pub fn finish(&mut self) {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            self.handle_line(String::from_utf8_lossy(&rest).trim_end_matches('\r'));
        }
        self.dispatch();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &str = concat!(
        "event: message_start\r\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-haiku-5-5\",",
        "\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":900,\"output_tokens\":1}}}\r\n",
        "\r\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n",
        "\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n",
        "\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n",
        "\n"
    );

    fn check(u: &Usage) {
        assert_eq!(u.message_id.as_deref(), Some("msg_1"));
        assert_eq!(u.response_model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(u.input_tokens, Some(12));
        assert_eq!(u.cache_creation_input_tokens, Some(100));
        assert_eq!(u.cache_read_input_tokens, Some(900));
        assert_eq!(u.output_tokens, Some(42));
        assert_eq!(u.stop_reason.as_deref(), Some("end_turn"));
    }

    #[test]
    fn parses_whole_stream() {
        let mut p = SseUsageParser::default();
        p.feed(STREAM.as_bytes());
        p.finish();
        check(&p.usage);
        assert_eq!(p.events_seen, 4);
    }

    #[test]
    fn parses_stream_split_at_every_byte() {
        let mut p = SseUsageParser::default();
        for b in STREAM.as_bytes() {
            p.feed(std::slice::from_ref(b));
        }
        p.finish();
        check(&p.usage);
    }

    #[test]
    fn parses_stream_error_event() {
        let mut p = SseUsageParser::default();
        p.feed(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n");
        p.finish();
        assert_eq!(p.usage.error_type.as_deref(), Some("overloaded_error"));
    }

    #[test]
    fn parses_json_bodies() {
        let msg = br#"{"id":"msg_2","type":"message","model":"claude-opus-5-5","stop_reason":"tool_use","usage":{"input_tokens":5,"output_tokens":7}}"#;
        let u = Usage::from_json_body(msg);
        assert_eq!(u.response_model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(u.output_tokens, Some(7));
        assert_eq!(u.stop_reason.as_deref(), Some("tool_use"));

        let err = br#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
        assert_eq!(
            Usage::from_json_body(err).error_type.as_deref(),
            Some("rate_limit_error")
        );

        let count = br#"{"input_tokens":1234}"#;
        assert_eq!(Usage::from_json_body(count).input_tokens, Some(1234));
    }
}
