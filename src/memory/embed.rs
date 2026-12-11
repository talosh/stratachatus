//! OpenAI-compatible embeddings client.
//!
//! POSTs to `{server_url}/embeddings` with `{"model":"…","input":["…", …]}`
//! and returns `Vec<Vec<f32>>` in the same order.

use std::time::Duration;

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
            http: Client::builder()
                .connect_timeout(std::time::Duration::from_secs(2))
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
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

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Check the configured model with a short, real embedding request.
    pub async fn check(&self, timeout: Duration) -> Result<(), MemoryError> {
        let input = [self.cap("probe".into())];
        let reason = match tokio::time::timeout(timeout, self.request_batch(&input)).await {
            Ok(Ok(response)) => match response.data.as_slice() {
                [item] if item.index == 0 && !item.embedding.is_empty() => return Ok(()),
                _ => "response did not contain an embedding for the probe".into(),
            },
            Ok(Err(reason)) => reason,
            Err(_) => "embedding request timed out".into(),
        };
        let address = reqwest::Url::parse(&self.server.url)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|_| self.server.name.clone());
        Err(MemoryError::Http(format!(
            "embedding endpoint at {address} failed for model '{}': {reason}",
            self.model
        )))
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
        let Ok(parsed) = self.request_batch(inputs).await else {
            return Ok(None);
        };

        let mut out = vec![Vec::new(); parsed.data.len()];
        for item in parsed.data {
            if item.index < out.len() {
                out[item.index] = item.embedding;
            }
        }
        Ok(Some(out))
    }

    async fn request_batch(&self, inputs: &[String]) -> Result<EmbedResponse, String> {
        let url = format!("{}/embeddings", self.server.url.trim_end_matches('/'));
        let body = EmbedRequest {
            model: &self.model,
            input: inputs,
        };
        let mut req = self.http.post(&url).json(&body);
        if let Some(ref key) = self.server.api_key {
            req = req.bearer_auth(key);
        }

        let describe = |err: reqwest::Error| {
            if err.is_connect() {
                "could not connect".into()
            } else {
                err.without_url().to_string()
            }
        };
        let response = req.send().await.map_err(describe)?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        response.json().await.map_err(describe)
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
