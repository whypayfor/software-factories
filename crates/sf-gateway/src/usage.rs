//! Extract token usage from provider responses.

use serde_json::Value;

/// Maximum number of bytes kept for one unfinished SSE event.
const MAX_EVENT_BYTES: usize = 1024 * 1024;

/// The provider wire format of a model response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    /// Anthropic Messages API.
    AnthropicMessages,
    /// OpenAI Chat Completions API.
    OpenAiChat,
}

/// Token counts read from a provider response, before pricing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawUsage {
    /// Uncached input tokens.
    pub input_tokens: u64,
    /// Input tokens served from the provider's prompt cache.
    pub cached_input_tokens: u64,
    /// Output tokens, including reasoning.
    pub output_tokens: u64,
}

/// Failure to read usage from a provider response.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    /// The response body was not valid JSON.
    #[error("response body is not valid json")]
    InvalidJson(#[from] serde_json::Error),
    /// The response body did not contain a usage object.
    #[error("response body has no usage")]
    MissingUsage,
}

/// Extract token usage from a complete non-streaming response body.
pub fn usage_from_json(format: WireFormat, body: &[u8]) -> Result<RawUsage, UsageError> {
    let value: Value = serde_json::from_slice(body)?;
    let usage = value
        .get("usage")
        .filter(|usage| usage.is_object())
        .ok_or(UsageError::MissingUsage)?;
    Ok(match format {
        WireFormat::AnthropicMessages => raw_from_anthropic_usage(usage),
        WireFormat::OpenAiChat => raw_from_openai_usage(usage),
    })
}

/// Tracks usage across the chunks of a streaming provider response.
#[derive(Debug)]
pub struct SseUsageTracker {
    format: WireFormat,
    buffer: Vec<u8>,
    data_lines: Vec<String>,
    event_bytes: usize,
    done: bool,
    anthropic: AnthropicFields,
    anthropic_seen: bool,
    openai_usage: Option<RawUsage>,
}

impl SseUsageTracker {
    /// Create a tracker for a stream in the given wire format.
    pub fn new(format: WireFormat) -> Self {
        Self {
            format,
            buffer: Vec::new(),
            data_lines: Vec::new(),
            event_bytes: 0,
            done: false,
            anthropic: AnthropicFields::default(),
            anthropic_seen: false,
            openai_usage: None,
        }
    }

    /// Feed raw bytes from the response stream as they pass through the proxy.
    pub fn feed(&mut self, chunk: &[u8]) {
        if self.done {
            return;
        }
        self.buffer.extend_from_slice(chunk);
        self.drain_lines();
        if self.done {
            self.buffer.clear();
            self.data_lines.clear();
            self.event_bytes = 0;
            return;
        }
        if self.buffer.len() > MAX_EVENT_BYTES || self.event_bytes > MAX_EVENT_BYTES {
            self.buffer.clear();
            self.data_lines.clear();
            self.event_bytes = 0;
        }
    }

    /// Return the usage seen in the stream, or `None` when none was seen.
    pub fn finish(self) -> Option<RawUsage> {
        match self.format {
            WireFormat::AnthropicMessages => {
                if self.anthropic_seen {
                    let fields = self.anthropic;
                    Some(RawUsage {
                        input_tokens: fields
                            .input_tokens
                            .saturating_add(fields.cache_creation_input_tokens),
                        cached_input_tokens: fields.cache_read_input_tokens,
                        output_tokens: fields.output_tokens,
                    })
                } else {
                    None
                }
            }
            WireFormat::OpenAiChat => self.openai_usage,
        }
    }

    fn drain_lines(&mut self) {
        let buf = std::mem::take(&mut self.buffer);
        let mut start = 0;
        while start < buf.len() && !self.done {
            let Some((end, term_len)) = find_line_end(&buf[start..]) else {
                break;
            };
            let line = String::from_utf8_lossy(&buf[start..start + end]);
            self.process_line(&line);
            start += end + term_len;
        }
        if !self.done {
            self.buffer.extend_from_slice(&buf[start..]);
        }
    }

    fn process_line(&mut self, line: &str) {
        if line.is_empty() {
            self.dispatch_event();
            return;
        }
        if let Some(value) = line.strip_prefix("data:") {
            let value = value.strip_prefix(' ').unwrap_or(value);
            if self.event_bytes.saturating_add(value.len()) > MAX_EVENT_BYTES {
                self.data_lines.clear();
                self.event_bytes = 0;
                return;
            }
            self.event_bytes += value.len();
            self.data_lines.push(value.to_owned());
        }
    }

    fn dispatch_event(&mut self) {
        if self.data_lines.is_empty() {
            self.event_bytes = 0;
            return;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        self.event_bytes = 0;
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "[DONE]" {
            self.done = true;
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        match self.format {
            WireFormat::AnthropicMessages => self.apply_anthropic_event(&value),
            WireFormat::OpenAiChat => self.apply_openai_event(&value),
        }
    }

    fn apply_anthropic_event(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(usage) = value
                    .get("message")
                    .and_then(|message| message.get("usage"))
                    .filter(|usage| usage.is_object())
                {
                    self.anthropic_seen = true;
                    self.update_anthropic_fields(usage);
                }
            }
            Some("message_delta") => {
                if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
                    self.anthropic_seen = true;
                    self.update_anthropic_fields(usage);
                }
            }
            _ => {}
        }
    }

    fn update_anthropic_fields(&mut self, usage: &Value) {
        if let Some(value) = usage.get("input_tokens").and_then(Value::as_u64) {
            self.anthropic.input_tokens = value;
        }
        if let Some(value) = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.anthropic.cache_creation_input_tokens = value;
        }
        if let Some(value) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.anthropic.cache_read_input_tokens = value;
        }
        if let Some(value) = usage.get("output_tokens").and_then(Value::as_u64) {
            self.anthropic.output_tokens = value;
        }
    }

    fn apply_openai_event(&mut self, value: &Value) {
        if let Some(usage) = value.get("usage").filter(|usage| usage.is_object()) {
            self.openai_usage = Some(raw_from_openai_usage(usage));
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct AnthropicFields {
    input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: u64,
}

fn raw_from_anthropic_usage(usage: &Value) -> RawUsage {
    let input_tokens = u64_field(usage, "input_tokens");
    let cache_creation = u64_field(usage, "cache_creation_input_tokens");
    RawUsage {
        input_tokens: input_tokens.saturating_add(cache_creation),
        cached_input_tokens: u64_field(usage, "cache_read_input_tokens"),
        output_tokens: u64_field(usage, "output_tokens"),
    }
}

fn raw_from_openai_usage(usage: &Value) -> RawUsage {
    let prompt_tokens = u64_field(usage, "prompt_tokens");
    let cached_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    RawUsage {
        input_tokens: prompt_tokens.saturating_sub(cached_tokens),
        cached_input_tokens: cached_tokens,
        output_tokens: u64_field(usage, "completion_tokens"),
    }
}

fn u64_field(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn find_line_end(buf: &[u8]) -> Option<(usize, usize)> {
    for (index, &byte) in buf.iter().enumerate() {
        if byte == b'\n' {
            return Some((index, 1));
        }
        if byte == b'\r' {
            return match buf.get(index + 1) {
                Some(b'\n') => Some((index, 2)),
                Some(_) => Some((index, 1)),
                None => None,
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANTHROPIC_BODY: &str = r#"{
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "hi"}],
        "model": "claude-sonnet",
        "usage": {
            "input_tokens": 100,
            "cache_creation_input_tokens": 20,
            "cache_read_input_tokens": 300,
            "output_tokens": 50
        }
    }"#;

    const OPENAI_BODY: &str = r#"{
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 1000,
            "completion_tokens": 250,
            "total_tokens": 1250,
            "prompt_tokens_details": {"cached_tokens": 400}
        }
    }"#;

    const ANTHROPIC_STREAM: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet\",\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":300,\"output_tokens\":1}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"héllo ✓\"}}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":50}}\n\
\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\
\n";

    const OPENAI_STREAM: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\
\n\
data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":250,\"total_tokens\":1250,\"prompt_tokens_details\":{\"cached_tokens\":400}}}\n\
\n\
data: [DONE]\n\
\n";

    #[test]
    fn anthropic_non_streaming_extracts_uncached_input_and_cache() {
        let usage = usage_from_json(WireFormat::AnthropicMessages, ANTHROPIC_BODY.as_bytes())
            .expect("valid usage");
        assert_eq!(
            usage,
            RawUsage {
                input_tokens: 120,
                cached_input_tokens: 300,
                output_tokens: 50,
            }
        );
    }

    #[test]
    fn anthropic_non_streaming_missing_fields_are_zero() {
        let body = r#"{"usage":{"input_tokens":42,"output_tokens":7}}"#;
        let usage =
            usage_from_json(WireFormat::AnthropicMessages, body.as_bytes()).expect("valid usage");
        assert_eq!(
            usage,
            RawUsage {
                input_tokens: 42,
                cached_input_tokens: 0,
                output_tokens: 7,
            }
        );
    }

    #[test]
    fn openai_non_streaming_subtracts_cached_tokens() {
        let usage =
            usage_from_json(WireFormat::OpenAiChat, OPENAI_BODY.as_bytes()).expect("valid usage");
        assert_eq!(
            usage,
            RawUsage {
                input_tokens: 600,
                cached_input_tokens: 400,
                output_tokens: 250,
            }
        );
    }

    #[test]
    fn openai_non_streaming_without_details_counts_all_prompt_as_input() {
        let body = r#"{"usage":{"prompt_tokens":900,"completion_tokens":100}}"#;
        let usage = usage_from_json(WireFormat::OpenAiChat, body.as_bytes()).expect("valid usage");
        assert_eq!(
            usage,
            RawUsage {
                input_tokens: 900,
                cached_input_tokens: 0,
                output_tokens: 100,
            }
        );
    }

    #[test]
    fn openai_non_streaming_saturates_when_cached_exceeds_prompt() {
        let body = r#"{"usage":{"prompt_tokens":100,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":150}}}"#;
        let usage = usage_from_json(WireFormat::OpenAiChat, body.as_bytes()).expect("valid usage");
        assert_eq!(
            usage,
            RawUsage {
                input_tokens: 0,
                cached_input_tokens: 150,
                output_tokens: 5,
            }
        );
    }

    #[test]
    fn missing_usage_is_an_error() {
        let error = usage_from_json(WireFormat::AnthropicMessages, br#"{"id":"msg_1"}"#)
            .expect_err("missing usage");
        assert!(matches!(error, UsageError::MissingUsage));

        let error =
            usage_from_json(WireFormat::OpenAiChat, br#"{"usage":null}"#).expect_err("null usage");
        assert!(matches!(error, UsageError::MissingUsage));
    }

    #[test]
    fn invalid_json_body_is_an_error() {
        let error =
            usage_from_json(WireFormat::AnthropicMessages, b"{not json").expect_err("invalid json");
        assert!(matches!(error, UsageError::InvalidJson(_)));
    }

    #[test]
    fn anthropic_stream_accumulates_message_start_and_delta() {
        let mut tracker = SseUsageTracker::new(WireFormat::AnthropicMessages);
        tracker.feed(ANTHROPIC_STREAM.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 120,
                cached_input_tokens: 300,
                output_tokens: 50,
            })
        );
    }

    #[test]
    fn anthropic_stream_delta_replaces_only_fields_it_contains() {
        let stream = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":300,\"output_tokens\":1}}}\n\n\
data: {\"type\":\"message_delta\",\"usage\":{\"input_tokens\":150,\"output_tokens\":60}}\n\n";
        let mut tracker = SseUsageTracker::new(WireFormat::AnthropicMessages);
        tracker.feed(stream.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 170,
                cached_input_tokens: 300,
                output_tokens: 60,
            })
        );
    }

    #[test]
    fn openai_stream_takes_last_non_null_usage() {
        let stream = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10}}\n\n\
data: {\"choices\":[],\"usage\":null}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":250,\"prompt_tokens_details\":{\"cached_tokens\":400}}}\n\n\
data: [DONE]\n\n";
        let mut tracker = SseUsageTracker::new(WireFormat::OpenAiChat);
        tracker.feed(stream.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 600,
                cached_input_tokens: 400,
                output_tokens: 250,
            })
        );
    }

    #[test]
    fn openai_done_ends_the_stream() {
        let stream = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n\
data: [DONE]\n\n";
        let mut tracker = SseUsageTracker::new(WireFormat::OpenAiChat);
        tracker.feed(stream.as_bytes());
        tracker.feed(
            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":999,\"completion_tokens\":999}}\n\n",
        );
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 10,
                cached_input_tokens: 0,
                output_tokens: 2,
            })
        );
    }

    #[test]
    fn stream_fed_one_byte_at_a_time_matches_fed_whole() {
        let cases = [
            (
                WireFormat::AnthropicMessages,
                ANTHROPIC_STREAM,
                RawUsage {
                    input_tokens: 120,
                    cached_input_tokens: 300,
                    output_tokens: 50,
                },
            ),
            (
                WireFormat::OpenAiChat,
                OPENAI_STREAM,
                RawUsage {
                    input_tokens: 600,
                    cached_input_tokens: 400,
                    output_tokens: 250,
                },
            ),
        ];
        for (format, stream, expected) in cases {
            let mut whole = SseUsageTracker::new(format);
            whole.feed(stream.as_bytes());
            let whole_usage = whole.finish();
            assert_eq!(whole_usage, Some(expected));

            let mut byte_by_byte = SseUsageTracker::new(format);
            for byte in stream.as_bytes() {
                byte_by_byte.feed(std::slice::from_ref(byte));
            }
            assert_eq!(byte_by_byte.finish(), whole_usage);
        }
    }

    #[test]
    fn stream_without_usage_returns_none() {
        let anthropic = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
        let mut tracker = SseUsageTracker::new(WireFormat::AnthropicMessages);
        tracker.feed(anthropic.as_bytes());
        assert_eq!(tracker.finish(), None);

        let openai = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n\
data: [DONE]\n\n";
        let mut tracker = SseUsageTracker::new(WireFormat::OpenAiChat);
        tracker.feed(openai.as_bytes());
        assert_eq!(tracker.finish(), None);
    }

    #[test]
    fn malformed_data_lines_are_ignored_for_both_formats() {
        let anthropic = "data: {not json}\n\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":300,\"output_tokens\":1}}}\n\n\
data: not-json-at-all\n\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":50}}\n\n";
        let mut tracker = SseUsageTracker::new(WireFormat::AnthropicMessages);
        tracker.feed(anthropic.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 120,
                cached_input_tokens: 300,
                output_tokens: 50,
            })
        );

        let openai = "data: {oops\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":250,\"prompt_tokens_details\":{\"cached_tokens\":400}}}\n\n\
data: {\"choices\":[],\"usage\":\"nope\"}\n\n\
data: [DONE]\n\n";
        let mut tracker = SseUsageTracker::new(WireFormat::OpenAiChat);
        tracker.feed(openai.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 600,
                cached_input_tokens: 400,
                output_tokens: 250,
            })
        );
    }

    #[test]
    fn crlf_line_endings_parse_the_same() {
        let anthropic = "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":20,\"cache_read_input_tokens\":300,\"output_tokens\":1}}}\r\n\r\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":50}}\r\n\r\n";
        let mut tracker = SseUsageTracker::new(WireFormat::AnthropicMessages);
        tracker.feed(anthropic.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 120,
                cached_input_tokens: 300,
                output_tokens: 50,
            })
        );

        let openai = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":250,\"prompt_tokens_details\":{\"cached_tokens\":400}}}\r\n\r\n\
data: [DONE]\r\n\r\n";
        let mut tracker = SseUsageTracker::new(WireFormat::OpenAiChat);
        tracker.feed(openai.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 600,
                cached_input_tokens: 400,
                output_tokens: 250,
            })
        );
    }

    #[test]
    fn oversized_unfinished_event_is_discarded() {
        let mut tracker = SseUsageTracker::new(WireFormat::OpenAiChat);
        let garbage = vec![b'x'; MAX_EVENT_BYTES + 1];
        tracker.feed(&garbage);
        tracker.feed(OPENAI_STREAM.as_bytes());
        assert_eq!(
            tracker.finish(),
            Some(RawUsage {
                input_tokens: 600,
                cached_input_tokens: 400,
                output_tokens: 250,
            })
        );
    }
}
