//! The inference boundary.
//!
//! Everything above this line is protocol; everything below is a vendor. The
//! `Reasoner` trait is the seam, so an agent's model is a deployment choice
//! rather than an architectural one — which matters here, because the whole
//! premise is that agents are disposable and the graph is not.
//!
//! There is no maintained official Anthropic SDK for Rust (the community
//! `anthropic` and `anthropic-sdk` crates were last published in 2024), so
//! [`ClaudeReasoner`] talks to the Messages API over HTTP with `reqwest`.
//! That is the documented approach for languages without a first-party SDK.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use nctx_core::Rendered;

/// What an agent decided to contribute after reading its context.
#[derive(Debug, Clone)]
pub struct Contribution {
    pub text: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tokens written into the prompt cache on this call.
    pub cache_creation_input_tokens: u64,
    /// Tokens served *from* the cache. If this stays zero across successive
    /// cycles on the same DAG, the stable prefix is not actually stable and
    /// the projection needs looking at.
    pub cache_read_input_tokens: u64,
}

#[allow(async_fn_in_trait)]
pub trait Reasoner {
    /// Read a projected context and produce a contribution.
    async fn reason(&self, system: &str, ctx: &Rendered) -> anyhow::Result<Contribution>;

    /// Exact token count for a rendered projection, if the provider offers
    /// one. Used to true up the estimator's guess before committing to a
    /// context window.
    async fn count_tokens(&self, _system: &str, _ctx: &Rendered) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }
}

const API: &str = "https://api.anthropic.com/v1";
const VERSION: &str = "2023-06-01";
/// Server-side refusal fallback: on a policy decline the API re-runs the same
/// request on a fallback model inside the same call.
const BETA_FALLBACK: &str = "server-side-fallback-2026-07-01";

pub struct ClaudeReasoner {
    http: reqwest::Client,
    api_key: String,
    model: String,
    max_tokens: u32,
    effort: String,
}

impl ClaudeReasoner {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            http: reqwest::Client::builder()
                // Long-horizon reasoning turns can run for minutes.
                .timeout(Duration::from_secs(900))
                .build()
                .expect("reqwest client"),
            api_key: api_key.into(),
            model: "claude-opus-5".to_string(),
            max_tokens: 16_000,
            effort: "high".to_string(),
        }
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let key = std::env::var("ANTHROPIC_API_KEY")
            .map_err(|_| anyhow::anyhow!("ANTHROPIC_API_KEY is not set"))?;
        Ok(Self::new(key))
    }

    pub fn model(mut self, m: impl Into<String>) -> Self {
        self.model = m.into();
        self
    }

    pub fn effort(mut self, e: impl Into<String>) -> Self {
        self.effort = e.into();
        self
    }

    pub fn max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = n;
        self
    }

    /// Lay the projection out so the cache breakpoint falls exactly on the
    /// boundary the projection already computed.
    ///
    /// Request order is `tools` -> `system` -> `messages`, and a cache entry
    /// is a prefix match: any byte that changes invalidates everything after
    /// it. So the settled part of the graph goes in `system` behind a
    /// breakpoint, and the live frontier goes in `messages` after it. That is
    /// the same split the DAG makes for its own reasons — summarised history
    /// versus active frontier — which is the pleasant part: compressing old
    /// subgraphs is what *makes* the prefix cacheable.
    fn body(&self, system: &str, ctx: &Rendered) -> Value {
        json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "thinking": { "type": "adaptive", "display": "summarized" },
            "output_config": { "effort": self.effort },
            "fallbacks": "default",
            "system": [
                { "type": "text", "text": system },
                {
                    "type": "text",
                    "text": ctx.stable_prefix,
                    "cache_control": { "type": "ephemeral", "ttl": "1h" }
                }
            ],
            "messages": [
                { "role": "user", "content": ctx.volatile_tail }
            ]
        })
    }
}

#[derive(Deserialize)]
struct MessagesResponse {
    content: Vec<Block>,
    #[serde(default)]
    usage: Usage,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<Value>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    text: String,
}

impl Reasoner for ClaudeReasoner {
    async fn reason(&self, system: &str, ctx: &Rendered) -> anyhow::Result<Contribution> {
        let resp = self
            .http
            .post(format!("{API}/messages"))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", VERSION)
            .header("anthropic-beta", BETA_FALLBACK)
            .json(&self.body(system, ctx))
            .send()
            .await?;

        let status = resp.status();
        let raw = resp.text().await?;
        if !status.is_success() {
            anyhow::bail!("messages api returned {status}: {raw}");
        }
        let parsed: MessagesResponse = serde_json::from_str(&raw)?;

        // A refusal arrives as HTTP 200 with `stop_reason: "refusal"`, so the
        // status check above does not catch it.
        if parsed.stop_reason.as_deref() == Some("refusal") {
            anyhow::bail!(
                "model declined the request: {}",
                parsed
                    .stop_details
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "no detail".into())
            );
        }

        // `thinking` blocks are also in `content`; only `text` is the answer.
        let text = parsed
            .content
            .iter()
            .filter(|b| b.ty == "text")
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("");

        Ok(Contribution {
            text,
            usage: parsed.usage,
        })
    }

    async fn count_tokens(&self, system: &str, ctx: &Rendered) -> anyhow::Result<Option<u64>> {
        let mut body = self.body(system, ctx);
        // The counting endpoint rejects generation-only parameters.
        if let Some(obj) = body.as_object_mut() {
            for k in ["max_tokens", "output_config", "fallbacks"] {
                obj.remove(k);
            }
        }
        let resp = self
            .http
            .post(format!("{API}/messages/count_tokens"))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", VERSION)
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let v: Value = resp.json().await?;
        Ok(v.get("input_tokens").and_then(Value::as_u64))
    }
}

/// A reasoner that contributes a fixed string. Lets the agent loop, the
/// projection and the publish path be exercised end to end without an API
/// key or a bill.
pub struct EchoReasoner(pub String);

impl Reasoner for EchoReasoner {
    async fn reason(&self, _system: &str, ctx: &Rendered) -> anyhow::Result<Contribution> {
        Ok(Contribution {
            text: self.0.clone(),
            usage: Usage {
                input_tokens: (ctx.stable_prefix.len() + ctx.volatile_tail.len()) as u64 / 4,
                ..Default::default()
            },
        })
    }
}
