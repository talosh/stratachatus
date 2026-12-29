//! Context-window size discovery and token-count formatting.
//!
//! OpenAI-compatible servers do not agree on where they report the context
//! size, so several spellings are tried:
//!   /v1/models  data[].context_length | max_context_length | max_model_len |
//!               limit.context | meta.n_ctx    (strata, vLLM, llama-swap, ...)
//!   /props      default_generation_settings.n_ctx | n_ctx   (llama.cpp server)
//! `meta.n_ctx_train` (llama.cpp /v1/models) is the training context, not the
//! configured one, so it is deliberately not used.

use serde_json::Value;

fn as_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64).filter(|&n| n > 0)
}

fn limit_of_model(m: &Value) -> Option<u64> {
    as_u64(m.get("context_length"))
        .or_else(|| as_u64(m.get("max_context_length")))
        .or_else(|| as_u64(m.get("max_model_len")))
        .or_else(|| as_u64(m.pointer("/limit/context")))
        .or_else(|| as_u64(m.pointer("/meta/n_ctx")))
}

/// Context size for `model` from a /models response. Uses the entry whose id
/// matches; if none matches but the server lists exactly one model (a
/// single-model server ignores the requested name), uses that one.
pub fn limit_from_models(resp: &Value, model: &str) -> Option<u64> {
    let data = resp.get("data")?.as_array()?;
    let entry = data
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(model))
        .or_else(|| (data.len() == 1).then(|| &data[0]))?;
    limit_of_model(entry)
}

/// What a /models entry says about the model beyond its context.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelInfo {
    /// The one model a single-model server lists, when it is not the name
    /// chatus asked for (the server ignores that name).
    pub served: Option<String>,
    /// `reasoning_efforts`: the effort words the model takes.
    pub efforts: Option<Vec<String>>,
    /// `thinking_off`: whether thinking can be turned off.
    pub thinking_off: Option<bool>,
}

/// `ModelInfo` for `model`, from the same entry `limit_from_models` reads.
pub fn info_from_models(resp: &Value, model: &str) -> ModelInfo {
    let Some(data) = resp.get("data").and_then(Value::as_array) else {
        return ModelInfo::default();
    };
    let named = data
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(model));
    let Some(entry) = named.or_else(|| (data.len() == 1).then(|| &data[0])) else {
        return ModelInfo::default();
    };
    let id = entry.get("id").and_then(Value::as_str);
    ModelInfo {
        served: id
            .filter(|id| named.is_none() && !id.is_empty())
            .map(str::to_string),
        efforts: entry
            .get("reasoning_efforts")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            }),
        thinking_off: entry.get("thinking_off").and_then(Value::as_bool),
    }
}

/// How many requests the server runs at once (llama.cpp and strata /props).
pub fn slots_from_props(resp: &Value) -> Option<u32> {
    as_u64(resp.get("total_slots")).and_then(|n| u32::try_from(n).ok())
}

pub fn limit_from_props(resp: &Value) -> Option<u64> {
    as_u64(resp.pointer("/default_generation_settings/n_ctx")).or_else(|| as_u64(resp.get("n_ctx")))
}

/// Server root for non-/v1 endpoints: "http://h:8080/v1" -> "http://h:8080".
pub fn server_root(url: &str) -> &str {
    let u = url.trim_end_matches('/');
    u.strip_suffix("/v1").unwrap_or(u)
}

/// Compact token count: 950, 12.3k, 262k, 1.05M.
pub fn short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..100_000 => format!("{:.1}k", n as f64 / 1e3),
        100_000..1_000_000 => format!("{}k", n / 1_000),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// Thousands separators: 262144 -> "262,144".
pub fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slots_come_from_props() {
        assert_eq!(slots_from_props(&json!({"total_slots": 1})), Some(1));
        assert_eq!(
            slots_from_props(&json!({"total_slots": 4, "n_ctx": 8192})),
            Some(4)
        );
        assert_eq!(slots_from_props(&json!({"n_ctx": 8192})), None);
        assert_eq!(slots_from_props(&json!({"total_slots": 0})), None);
    }

    #[test]
    fn strata_models_response() {
        // Shape returned by strata 0.1.69.
        let r = json!({"object":"list","data":[{"id":"qwen3.8-flash","context_length":262144,
            "max_model_len":262144,"limit":{"context":262144,"output":262136},"meta":{"n_ctx":262144}}]});
        assert_eq!(limit_from_models(&r, "qwen3.8-flash"), Some(262144));
        // Configured model name differs, but it is the only model.
        assert_eq!(limit_from_models(&r, "strata-q5-2x"), Some(262144));
    }

    #[test]
    fn picks_matching_model_among_several() {
        let r =
            json!({"data":[{"id":"a","max_model_len":4096},{"id":"b","limit":{"context":32768}}]});
        assert_eq!(limit_from_models(&r, "b"), Some(32768));
        assert_eq!(limit_from_models(&r, "c"), None, "ambiguous: no guess");
    }

    #[test]
    fn llama_cpp_models_has_only_training_ctx() {
        let r = json!({"data":[{"id":"m","meta":{"n_ctx_train":131072}}]});
        assert_eq!(limit_from_models(&r, "m"), None);
    }

    #[test]
    fn props_response() {
        assert_eq!(
            limit_from_props(&json!({"default_generation_settings":{"n_ctx":8192}})),
            Some(8192)
        );
        assert_eq!(limit_from_props(&json!({"n_ctx":4096})), Some(4096));
        assert_eq!(limit_from_props(&json!({"n_ctx":0})), None);
    }

    #[test]
    fn root_url() {
        assert_eq!(server_root("http://h:8080/v1"), "http://h:8080");
        assert_eq!(server_root("http://h:8080/v1/"), "http://h:8080");
        assert_eq!(server_root("http://h:11434"), "http://h:11434");
    }

    #[test]
    fn formatting() {
        assert_eq!(short(950), "950");
        assert_eq!(short(12_345), "12.3k");
        assert_eq!(short(262_144), "262k");
        assert_eq!(short(1_048_576), "1.05M");
        assert_eq!(grouped(262_144), "262,144");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_000_000), "1,000,000");
    }

    #[test]
    fn levels_and_the_served_name_come_from_models() {
        let r = json!({"object":"list","data":[{"id":"nemochonk-nano","context_length":131072,
            "reasoning_efforts":["low","medium","high"],"thinking_off":false}]});
        let info = info_from_models(&r, "strata-q5-2x");
        assert_eq!(info.served.as_deref(), Some("nemochonk-nano"));
        assert_eq!(
            info.efforts,
            Some(vec!["low".into(), "medium".into(), "high".into()])
        );
        assert_eq!(info.thinking_off, Some(false));
        // asked by its own name: nothing to rename
        assert_eq!(info_from_models(&r, "nemochonk-nano").served, None);
        // a server that says nothing about levels
        let old = json!({"data":[{"id":"a","context_length":1},{"id":"b"}]});
        assert_eq!(info_from_models(&old, "a"), ModelInfo::default());
        assert_eq!(info_from_models(&old, "c"), ModelInfo::default());
    }
}
