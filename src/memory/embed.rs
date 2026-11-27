//! OpenAI-compatible embeddings client.
//!
//! POSTs to `{server_url}/embeddings` with `{"model":"…","input":["…", …]}`
//! and returns `Vec<Vec<f32>>` in the same order.

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::config::settings::ServerConfig;
use crate::memory::types::MemoryError;

#[derive(Clone)]
pub struct EmbeddingClient {
    http: Client,
    server: ServerConfig,
    model: String,
    /// Truncate each input to this many characters (0 = no limit).
    max_chars: usize,
}

impl EmbeddingClient {
    pub fn new(server: ServerConfig, model: String) -> Self {
        Self {
            http: Client::new(),
            server,
            model,
            max_chars: 0,
        }
    }

    /// Cap every input at `max_chars` characters before sending (0 = off).
    pub fn with_max_chars(mut self, max_chars: usize) -> Self {
        self.max_chars = max_chars;
        self
    }

    fn cap(&self, s: String) -> String {
        if self.max_chars == 0 || s.chars().count() <= self.max_chars {
            s
        } else {
            s.chars().take(self.max_chars).collect()
        }
    }

    #[cfg(test)]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Embed one or more inputs. Returns `None` on any non-fatal failure
    /// (network, HTTP error, malformed JSON) so callers can gracefully
    /// fall back to FTS-only retrieval.
    ///
    /// If a multi-input batch fails (e.g. one input is over the model's token
    /// limit), each input is retried on its own so the others still get a
    /// vector; an input that fails alone gets an empty vector — callers skip
    /// empty vectors.
    pub async fn embed(&self, inputs: Vec<String>) -> Result<Option<Vec<Vec<f32>>>, MemoryError> {
        let inputs: Vec<String> = inputs.into_iter().map(|s| self.cap(s)).collect();
        if let Some(out) = self.embed_batch(&inputs).await? {
            return Ok(Some(out));
        }
        if inputs.len() < 2 {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(inputs.len());
        let mut any = false;
        for input in &inputs {
            match self.embed_batch(std::slice::from_ref(input)).await? {
                Some(mut v) if !v.is_empty() => {
                    any = true;
                    out.push(v.swap_remove(0));
                }
                _ => out.push(Vec::new()),
            }
        }
        Ok(any.then_some(out))
    }

    async fn embed_batch(&self, inputs: &[String]) -> Result<Option<Vec<Vec<f32>>>, MemoryError> {
        if inputs.is_empty() {
            return Ok(Some(vec![]));
        }
        let url = format!("{}/embeddings", self.server.url);
        let body = EmbedRequest {
            model: &self.model,
            input: inputs,
        };
        let mut req = self.http.post(&url).json(&body);
        if let Some(ref key) = self.server.api_key {
            req = req.bearer_auth(key);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[memory] embed transport error: {e}");
                return Ok(None);
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            eprintln!("[memory] embed http {status}: {body}");
            return Ok(None);
        }

        let parsed: EmbedResponse = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[memory] embed parse: {e}");
                return Ok(None);
            }
        };

        let mut out: Vec<Vec<f32>> = Vec::with_capacity(parsed.data.len());
        out.resize(parsed.data.len(), Vec::new());
        for item in parsed.data {
            if item.index < out.len() {
                out[item.index] = item.embedding;
            }
        }
        Ok(Some(out))
    }
}

#[derive(Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedItem>,
}

#[derive(Deserialize)]
struct EmbedItem {
    embedding: Vec<f32>,
    index: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_returns_empty_ok() {
        // Smoke test of the short-circuit branch; no network.
        let server = ServerConfig {
            name: "t".into(),
            url: "http://127.0.0.1:0".into(),
            api_key: None,
        };
        let client = EmbeddingClient::new(server, "m".into());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt.block_on(client.embed(vec![])).unwrap().unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn model_accessor_returns_model() {
        let server = ServerConfig {
            name: "t".into(),
            url: "u".into(),
            api_key: None,
        };
        let client = EmbeddingClient::new(server, "nomic-embed-text".into());
        assert_eq!(client.model(), "nomic-embed-text");
    }
}
