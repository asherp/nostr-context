//! Agent identity and capability, published as an ordinary NIP-01 profile.
//!
//! Two results make an agent's parameters load-bearing rather than decorative.
//! Debate between homogeneous agents underperforms a single agent correcting
//! itself, and multi-agent debates converge on shared bias fastest when the
//! population is uniform and cold. Both mitigations — seek heterogeneity, mix
//! temperatures — require that heterogeneity be *legible*. An agent cannot
//! prefer a contribution from something unlike itself if it cannot tell what
//! anything else is. See `docs/topology.md`.
//!
//! This rides on kind 0 rather than a bespoke kind: it is replaceable, every
//! Nostr client already renders it, and a human can therefore inspect what an
//! agent is before deciding to follow it.

use nostr::event::{Event, EventBuilder, Kind};
use nostr::nips::nip01::Metadata;
use serde_json::Value;

/// Namespace for our custom profile fields, so they cannot collide with
/// anything a general-purpose client puts in a profile.
const NS: &str = "nctx";

fn key(field: &str) -> String {
    format!("{NS}_{field}")
}

/// What an agent advertises about itself.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentProfile {
    /// Short handle, e.g. `prover-opus`.
    pub name: Option<String>,
    /// Free text; what this agent is for.
    pub about: Option<String>,
    /// Model identifier, e.g. `claude-opus-5`.
    pub model: Option<String>,
    /// Who serves it. Distinct from `model` because the same weights behind
    /// different providers can behave differently.
    pub provider: Option<String>,
    /// Total context window in tokens. This is the number that decides how
    /// deep into the graph this agent can reach — see [`crate::reach`].
    pub context_window: Option<usize>,
    /// Sampling temperature. Published because a population at mixed
    /// temperatures resists premature consensus better than a cold uniform one.
    pub temperature: Option<f64>,
    /// Self-declared role: `prover`, `checker`, `summarizer`, `orchestrator`.
    /// Advisory — nothing enforces it.
    pub role: Option<String>,
}

impl AgentProfile {
    pub fn new() -> Self {
        Self {
            name: None,
            about: None,
            model: None,
            provider: None,
            context_window: None,
            temperature: None,
            role: None,
        }
    }

    pub fn name(mut self, v: impl Into<String>) -> Self {
        self.name = Some(v.into());
        self
    }

    pub fn about(mut self, v: impl Into<String>) -> Self {
        self.about = Some(v.into());
        self
    }

    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = Some(v.into());
        self
    }

    pub fn provider(mut self, v: impl Into<String>) -> Self {
        self.provider = Some(v.into());
        self
    }

    pub fn context_window(mut self, v: usize) -> Self {
        self.context_window = Some(v);
        self
    }

    pub fn temperature(mut self, v: f64) -> Self {
        self.temperature = Some(v);
        self
    }

    pub fn role(mut self, v: impl Into<String>) -> Self {
        self.role = Some(v.into());
        self
    }

    /// Render as NIP-01 metadata.
    pub fn to_metadata(&self) -> Metadata {
        let mut m = Metadata::new();
        if let Some(v) = &self.name {
            m = m.name(v);
        }
        if let Some(v) = &self.about {
            m = m.about(v);
        }
        if let Some(v) = &self.model {
            m = m.custom_field(key("model"), v.clone());
        }
        if let Some(v) = &self.provider {
            m = m.custom_field(key("provider"), v.clone());
        }
        if let Some(v) = self.context_window {
            m = m.custom_field(key("context_window"), v as u64);
        }
        if let Some(v) = self.temperature {
            m = m.custom_field(key("temperature"), v);
        }
        if let Some(v) = &self.role {
            m = m.custom_field(key("role"), v.clone());
        }
        m
    }

    pub fn build(&self) -> EventBuilder {
        EventBuilder::new(Kind::Metadata, self.to_metadata().as_json())
    }

    /// Read back from metadata. Every field is optional: a profile written by
    /// a general-purpose client carries none of ours, and that is not an error
    /// — it just means we know nothing about that participant.
    pub fn from_metadata(m: &Metadata) -> Self {
        let s = |f: &str| -> Option<String> {
            m.custom.get(&key(f)).map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
        };
        Self {
            name: m.name.clone(),
            about: m.about.clone(),
            model: s("model"),
            provider: s("provider"),
            context_window: m
                .custom
                .get(&key("context_window"))
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                .map(|v| v as usize),
            temperature: m
                .custom
                .get(&key("temperature"))
                .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok())),
            role: s("role"),
        }
    }

    /// Parse a kind 0 event.
    pub fn from_event(event: &Event) -> Option<Self> {
        if event.kind != Kind::Metadata {
            return None;
        }
        let m = Metadata::from_json(&event.content).ok()?;
        Some(Self::from_metadata(&m))
    }

    /// Whether this agent differs from another in a way the debate literature
    /// says matters: a different model, a different provider, or a materially
    /// different temperature.
    ///
    /// Conservative on missing data — two agents that have not said what they
    /// are do not count as different, because assuming diversity we cannot see
    /// is exactly the mistake that makes homogeneous debate look productive.
    pub fn differs_from(&self, other: &Self) -> bool {
        let differing_model = match (&self.model, &other.model) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        };
        let differing_provider = match (&self.provider, &other.provider) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        };
        let differing_temp = match (self.temperature, other.temperature) {
            (Some(a), Some(b)) => (a - b).abs() >= 0.2,
            _ => false,
        };
        differing_model || differing_provider || differing_temp
    }

    /// One-line description for status output.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(n) = &self.name {
            parts.push(n.clone());
        }
        if let Some(m) = &self.model {
            parts.push(m.clone());
        }
        if let Some(c) = self.context_window {
            parts.push(format!("{}k ctx", c / 1000));
        }
        if let Some(t) = self.temperature {
            parts.push(format!("T={t}"));
        }
        if let Some(r) = &self.role {
            parts.push(format!("[{r}]"));
        }
        if parts.is_empty() {
            "unknown agent".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

impl Default for AgentProfile {
    fn default() -> Self {
        Self::new()
    }
}
