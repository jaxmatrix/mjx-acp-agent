//! Read-only OpenViking retrieval. No default server, account or search root.

use std::{collections::HashSet, net::SocketAddr, time::Duration};

use reqwest::{Client, header::HeaderValue, redirect::Policy};
use serde::Serialize;
use serde_json::{Value, json};

const MAX_RESPONSE: usize = 256 * 1024;
const LIMIT: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum RecallError {
    #[error("invalid local recall configuration")]
    Config,
    #[error("recall requires a nonempty query of at most 4096 bytes")]
    Query,
    #[error("recall timed out")]
    Timeout,
    #[error("recall service unavailable")]
    Unavailable,
    #[error("invalid or oversized recall response")]
    Response,
}

fn transport_error(error: reqwest::Error) -> RecallError {
    if error.is_timeout() {
        RecallError::Timeout
    } else {
        RecallError::Unavailable
    }
}

/// Untrusted quoted data. The provider cannot supply tool calls or instructions.
#[derive(Serialize)]
pub struct Source {
    pub uri: String,
    pub excerpt: String,
    pub score: Option<f64>,
}

pub struct Recall {
    client: Client,
    endpoint: String,
    root: String,
    kind: &'static str,
    key: HeaderValue,
}

// Accept only unambiguous canonical paths. Never decode or resolve an alias.
fn segments(uri: &str) -> Option<Vec<&str>> {
    if uri.len() > 2048 {
        return None;
    }
    let parts: Vec<_> = uri.strip_prefix("viking://")?.split('/').collect();
    parts
        .iter()
        .all(|s| {
            !matches!(*s, "" | "." | "..")
                && s.chars().all(|c| c.is_alphanumeric() || "._-".contains(c))
        })
        .then_some(parts)
}

impl Recall {
    /// Use a provider-issued, identity-scoped credential supplied by the operator.
    pub fn new(address: SocketAddr, root: &str, api_key: &str) -> Result<Self, RecallError> {
        if !address.ip().is_loopback() || address.port() == 0 || api_key.trim().is_empty() {
            return Err(RecallError::Config);
        }
        let kind = match segments(root).ok_or(RecallError::Config)?.as_slice() {
            ["resources", _, ..] => "resource",
            ["user", _, "memories", _, ..] => "memory",
            _ => return Err(RecallError::Config),
        };
        let mut key = HeaderValue::from_str(api_key).map_err(|_| RecallError::Config)?;
        key.set_sensitive(true);
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(Duration::from_millis(1500))
            .build()
            .map_err(|_| RecallError::Config)?;
        Ok(Self {
            client,
            endpoint: format!("http://{address}/api/v1/search/search"),
            root: root.into(),
            kind,
            key,
        })
    }

    pub fn permits(&self, uri: &str) -> bool {
        segments(uri).is_some()
            && (uri == self.root
                || uri
                    .strip_prefix(&self.root)
                    .is_some_and(|rest| rest.starts_with('/')))
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Source>, RecallError> {
        if query.trim().is_empty() || query.len() > 4096 {
            return Err(RecallError::Query);
        }
        let mut response = self.client.post(&self.endpoint)
            .header("X-API-Key", self.key.clone())
            .json(&json!({"query":query, "target_uri":self.root,"context_type":self.kind,"mode":"list","limit":LIMIT}))
            .send().await.map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(RecallError::Unavailable);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > MAX_RESPONSE - body.len() {
                return Err(RecallError::Response);
            }
            body.extend_from_slice(&chunk);
        }
        let envelope: Value = serde_json::from_slice(&body).map_err(|_| RecallError::Response)?;
        if envelope["status"] != "ok" {
            return Err(RecallError::Response);
        }
        let category = if self.kind == "memory" {
            "memories"
        } else {
            "resources"
        };
        let hits = envelope["result"][category]
            .as_array()
            .ok_or(RecallError::Response)?;
        let mut seen = HashSet::new();
        Ok(hits
            .iter()
            .filter_map(|hit| {
                let uri = hit["uri"].as_str()?;
                let excerpt = hit["abstract"].as_str()?.trim();
                if hit["context_type"] != self.kind
                    || !self.permits(uri)
                    || excerpt.is_empty()
                    || excerpt.len() > 2048
                    || !seen.insert(uri)
                {
                    return None;
                }
                Some(Source {
                    uri: uri.into(),
                    excerpt: excerpt.into(),
                    score: hit["score"].as_f64(),
                })
            })
            .take(LIMIT)
            .collect())
    }
}

#[cfg(test)]
mod tests;
