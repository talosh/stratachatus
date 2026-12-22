use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    /// Ollama-specific: enable thinking/reasoning mode for supported models
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub think: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// llama.cpp/strata: extra chat-template variables, e.g. enable_thinking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_template_kwargs: Option<serde_json::Value>,
    /// OpenAI-style thinking level: none, low, medium, high, xhigh/max.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Hard cap on thinking tokens (strata/llama.cpp).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_budget_tokens: Option<u32>,
    /// The main conversation already in wire form (`crate::api::wire`):
    /// sent as `messages` instead of `messages` above, which is then empty.
    #[serde(skip)]
    pub wire: Option<std::sync::Arc<[crate::api::wire::Wire]>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Assistant reasoning returned in its own field (strata, llama.cpp,
    /// vLLM). Sent back so templates that keep reasoning across tool-loop
    /// steps see what the model actually produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: FunctionDefinition,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: FunctionCall,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    #[allow(dead_code)] // wire format; context use is prompt + completion
    pub total_tokens: u32,
    #[serde(default)]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    /// Filled in by the client from the same chunk's `timings`, or timed
    /// by chatus when the server sends none.
    #[serde(skip)]
    pub speed: Option<Speed>,
}

/// How fast one request was read and answered.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Speed {
    /// Prompt tokens read (not served from the cache).
    pub prefill_tokens: u64,
    /// Tokens per second; None when nothing was read or there is no clock.
    pub prefill_rate: Option<f64>,
    pub gen_tokens: u64,
    pub gen_rate: Option<f64>,
    /// Timed by chatus, network and queueing included, not by the server.
    pub measured: bool,
}

impl Speed {
    /// From llama.cpp's `timings` (strata sends the same names). Read field
    /// by field: an odd value must not cost the chunk that carries usage.
    pub fn from_timings(t: &serde_json::Value) -> Option<Self> {
        let num = |k: &str| {
            t.get(k)
                .and_then(serde_json::Value::as_f64)
                .filter(|x| x.is_finite() && *x >= 0.0)
        };
        let rate = |n: &str, ms: &str, per_second: &str| {
            num(per_second).filter(|r| *r > 0.0).or_else(|| {
                let (n, ms) = (num(n)?, num(ms)?);
                (n > 0.0 && ms > 0.0).then(|| n * 1000.0 / ms)
            })
        };
        let s = Self {
            prefill_tokens: num("prompt_n").unwrap_or(0.0) as u64,
            prefill_rate: rate("prompt_n", "prompt_ms", "prompt_per_second"),
            gen_tokens: num("predicted_n").unwrap_or(0.0) as u64,
            gen_rate: rate("predicted_n", "predicted_ms", "predicted_per_second"),
            measured: false,
        };
        (s.prefill_rate.is_some() || s.gen_rate.is_some()).then_some(s)
    }

    /// Timed by the client: the wait for the first token stands for reading
    /// the prompt, the time from first to last token for writing.
    pub fn measured(
        u: &Usage,
        sent: std::time::Instant,
        first: std::time::Instant,
        last: std::time::Instant,
    ) -> Option<Self> {
        let prefill_tokens = u64::from(
            u.prompt_tokens
                .saturating_sub(u.cached_tokens().unwrap_or(0)),
        );
        let gen_tokens = u64::from(u.completion_tokens);
        let wait = first.saturating_duration_since(sent).as_secs_f64();
        let writing = last.saturating_duration_since(first).as_secs_f64();
        let s = Self {
            prefill_tokens,
            prefill_rate: (prefill_tokens > 0 && wait > 0.0).then(|| prefill_tokens as f64 / wait),
            gen_tokens,
            // The first token ends the wait; the rest were written after it.
            gen_rate: (gen_tokens > 1 && writing > 0.0).then(|| (gen_tokens - 1) as f64 / writing),
            measured: true,
        };
        (s.prefill_rate.is_some() || s.gen_rate.is_some()).then_some(s)
    }
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct PromptTokensDetails {
    #[serde(default)]
    pub cached_tokens: Option<u32>,
}

impl Usage {
    /// Prompt tokens served from the server's prompt cache, if reported.
    pub fn cached_tokens(&self) -> Option<u32> {
        self.prompt_tokens_details.as_ref()?.cached_tokens
    }
}

// Response and delta types are populated by serde deserialization;
// not all fields are read by application code, but they must exist
// for correct JSON mapping.
#[allow(dead_code)]
#[derive(Debug, Deserialize, Clone)]
pub struct ChatResponse {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub choices: Vec<Choice>,
    pub usage: Option<Usage>,
    /// llama.cpp / strata: speeds of the request, on the chunk with usage.
    #[serde(default)]
    pub timings: Option<serde_json::Value>,
    /// Prompt reading progress (llama.cpp / strata, with `return_progress`).
    #[serde(default)]
    pub prompt_progress: Option<PromptProgress>,
}

/// llama.cpp's `prompt_progress`: `processed` counts from token 0, `cache` of
/// them came from the prompt cache, `time_ms` since reading started.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct PromptProgress {
    pub total: u64,
    #[serde(default)]
    pub cache: u64,
    pub processed: u64,
    #[serde(default)]
    pub time_ms: u64,
}

impl PromptProgress {
    /// Share of the uncached part read so far, 0.0..=1.0.
    pub fn fraction(&self) -> f64 {
        let work = self.total.saturating_sub(self.cache);
        if work == 0 {
            return 1.0;
        }
        (self.processed.saturating_sub(self.cache) as f64 / work as f64).min(1.0)
    }

    /// Seconds left at the rate so far; None until there is a rate.
    pub fn eta_secs(&self) -> Option<u64> {
        let done = self.processed.saturating_sub(self.cache);
        if done == 0 || self.time_ms == 0 {
            return None;
        }
        let left = self.total.saturating_sub(self.processed);
        Some((left as f64 * self.time_ms as f64 / done as f64 / 1000.0).round() as u64)
    }
}

#[allow(dead_code)]
#[derive(Debug, Deserialize, Clone)]
pub struct Choice {
    pub index: u32,
    pub message: Option<Message>,
    pub delta: Option<DeltaMessage>,
    pub finish_reason: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize, Clone)]
pub struct DeltaMessage {
    pub role: Option<String>,
    pub content: Option<String>,
    /// Streamed reasoning (`reasoning` on Ollama/OpenRouter).
    #[serde(default, alias = "reasoning")]
    pub reasoning_content: Option<String>,
    pub tool_calls: Option<Vec<DeltaToolCall>>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize, Clone)]
pub struct DeltaToolCall {
    pub index: u32,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub call_type: Option<String>,
    pub function: Option<DeltaFunctionCall>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct DeltaFunctionCall {
    pub name: Option<String>,
    pub arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ModelsResponse {
    pub data: Vec<ModelInfo>,
}

#[derive(Debug, Deserialize)]
pub struct ModelInfo {
    pub id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialize_chat_request_without_tools() {
        let req = ChatRequest {
            model: "llama3:8b".into(),
            messages: vec![Message {
                role: "user".into(),
                content: Some("hello".into()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }],
            stream: true,
            tools: None,
            think: false,
            max_tokens: None,
            chat_template_kwargs: None,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            wire: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("tools").is_none());
        assert_eq!(json["stream"], true);
    }

    #[test]
    fn deserialize_streaming_delta() {
        let json = r#"{"id":"chatcmpl-123","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        let delta = resp.choices[0].delta.as_ref().unwrap();
        assert_eq!(delta.content.as_deref(), Some("Hello"));
    }

    #[test]
    fn deserialize_tool_call_delta() {
        let json = r#"{"id":"chatcmpl-456","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"shell","arguments":""}}]},"finish_reason":null}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        let tc = &resp.choices[0]
            .delta
            .as_ref()
            .unwrap()
            .tool_calls
            .as_ref()
            .unwrap()[0];
        assert_eq!(tc.id.as_deref(), Some("call_abc"));
        assert_eq!(tc.function.as_ref().unwrap().name.as_deref(), Some("shell"));
    }

    #[test]
    fn deserialize_models_response() {
        let json = r#"{"data":[{"id":"llama3:8b"},{"id":"codellama:13b"}]}"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.data.len(), 2);
        assert_eq!(resp.data[0].id, "llama3:8b");
    }

    #[test]
    fn think_true_serializes() {
        let req = ChatRequest {
            model: "llama3:8b".into(),
            messages: vec![],
            stream: true,
            tools: None,
            think: true,
            max_tokens: None,
            chat_template_kwargs: None,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            wire: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["think"], true);
    }

    #[test]
    fn think_false_is_omitted() {
        let req = ChatRequest {
            model: "llama3:8b".into(),
            messages: vec![],
            stream: true,
            tools: None,
            think: false,
            max_tokens: None,
            chat_template_kwargs: None,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            wire: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("think").is_none());
    }

    #[test]
    fn message_optional_fields_omitted() {
        let msg = Message {
            role: "user".into(),
            content: Some("hello".into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert!(json.get("tool_calls").is_none());
        assert!(json.get("tool_call_id").is_none());
        assert_eq!(json["role"], "user");
        assert_eq!(json["content"], "hello");
    }

    #[test]
    fn message_with_tool_call_id() {
        let msg = Message {
            role: "tool".into(),
            content: Some("result".into()),
            tool_calls: None,
            tool_call_id: Some("call_123".into()),
            reasoning_content: None,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["tool_call_id"], "call_123");
    }

    #[test]
    fn tool_definition_roundtrip() {
        let def = ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: "test".into(),
                description: "A test tool".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
        };
        let json = serde_json::to_string(&def).unwrap();
        let parsed: ToolDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.function.name, "test");
        assert_eq!(parsed.tool_type, "function");
    }

    #[test]
    fn tool_call_serialization() {
        let tc = ToolCall {
            id: "call_abc".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: r#"{"command":"ls"}"#.into(),
            },
        };
        let json = serde_json::to_value(&tc).unwrap();
        assert_eq!(json["id"], "call_abc");
        assert_eq!(json["type"], "function");
        assert_eq!(json["function"]["name"], "shell");
    }

    #[test]
    fn deserialize_usage() {
        let json = r#"{"prompt_tokens":142,"completion_tokens":87,"total_tokens":229}"#;
        let usage: Usage = serde_json::from_str(json).unwrap();
        assert_eq!(usage.prompt_tokens, 142);
        assert_eq!(usage.completion_tokens, 87);
        assert_eq!(usage.total_tokens, 229);
    }

    #[test]
    fn chat_response_with_usage() {
        let json = r#"{"id":"1","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        let usage = resp.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.total_tokens, 15);
    }

    #[test]
    fn speed_comes_from_strata_timings() {
        let t = serde_json::json!({"cache_n": 46_900, "prompt_n": 312, "prompt_ms": 528.8,
            "prompt_per_second": 590.0, "predicted_n": 412, "predicted_ms": 9975.8,
            "predicted_per_second": 41.3, "draft_n": 10});
        let s = Speed::from_timings(&t).unwrap();
        assert_eq!((s.prefill_tokens, s.gen_tokens), (312, 412));
        assert_eq!((s.prefill_rate, s.gen_rate), (Some(590.0), Some(41.3)));
        assert!(!s.measured);
        // A fully cached prompt: strata sends null for the rate.
        let t = serde_json::json!({"prompt_n": 0, "prompt_ms": 3.0, "prompt_per_second": null,
            "predicted_n": 10, "predicted_ms": 500.0, "predicted_per_second": null});
        let s = Speed::from_timings(&t).unwrap();
        assert_eq!(s.prefill_rate, None);
        assert_eq!(s.gen_rate, Some(20.0), "derived from n and ms");
        assert_eq!(
            Speed::from_timings(&serde_json::json!({"save_ms": 4})),
            None
        );
    }

    #[test]
    fn odd_timings_keep_the_usage_chunk() {
        let json = r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15},"timings":{"prompt_n":"many"}}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert!(resp.usage.is_some());
        assert_eq!(Speed::from_timings(resp.timings.as_ref().unwrap()), None);
    }

    #[test]
    fn measured_speed_uses_the_first_and_last_token_times() {
        let sent = std::time::Instant::now();
        let first = sent + std::time::Duration::from_secs(2);
        let last = first + std::time::Duration::from_secs(10);
        let u = Usage {
            prompt_tokens: 1_200,
            completion_tokens: 401,
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(1_000),
            }),
            ..Default::default()
        };
        let s = Speed::measured(&u, sent, first, last).unwrap();
        assert_eq!(s.prefill_tokens, 200);
        assert_eq!(s.prefill_rate, Some(100.0));
        assert_eq!(s.gen_rate, Some(40.0));
        assert!(s.measured);
        let one = Usage {
            completion_tokens: 1,
            ..Default::default()
        };
        assert_eq!(Speed::measured(&one, sent, first, first), None);
    }

    #[test]
    fn chat_response_without_usage() {
        let json =
            r#"{"id":"1","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}]}"#;
        let resp: ChatResponse = serde_json::from_str(json).unwrap();
        assert!(resp.usage.is_none());
    }
}
