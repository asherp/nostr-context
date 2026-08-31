//! Projecting an unbounded DAG into a bounded context window.
//!
//! Every agent sees a different projection of the same graph, chosen by what
//! it can afford. The rules that matter:
//!
//! * **The root task is never dropped.** An agent that cannot afford the goal
//!   statement has no business contributing.
//! * **Nothing vanishes silently.** A node that does not fit is emitted as a
//!   one-line stub carrying its id, kind and author, so the model can always
//!   see that there is more and ask for it. Silent truncation is how a shared
//!   record turns into a rumour.
//! * **Summaries replace what they subsume, and say so.** A summary is only
//!   substituted for events it explicitly lists in `subsumes` edges.
//! * **The output is split into a stable prefix and a volatile tail.** Old,
//!   settled, summarised material is byte-for-byte identical between
//!   invocations; the live frontier is not. That split is what makes the
//!   prefix cacheable — see `Rendered`.

use std::collections::HashSet;

use nostr::event::{EventId, Kind};
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::dag::ContextDag;
use crate::kind::{self, *};

/// Estimates how much of a context window a string will occupy.
///
/// The default implementation is a character-ratio heuristic, which is fine
/// for *planning* a projection. Do not report its output as a token count:
/// for a real number, call the provider's token-counting endpoint. Keeping
/// this behind a trait means the node crate can swap in an exact counter
/// without the projection logic changing.
pub trait TokenEstimator {
    fn estimate(&self, text: &str) -> usize;
}

/// `len / divisor`, rounded up. ~4 bytes per token is a reasonable prior for
/// English prose and runs about 25% low on dense code or JSON.
#[derive(Debug, Clone, Copy)]
pub struct CharRatio(pub usize);

impl Default for CharRatio {
    fn default() -> Self {
        Self(4)
    }
}

impl TokenEstimator for CharRatio {
    fn estimate(&self, text: &str) -> usize {
        text.len().div_ceil(self.0.max(1))
    }
}

/// How many tokens the projection may occupy.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Total context window of the model.
    pub window: usize,
    /// Held back for the system prompt, the agent's own reasoning and its
    /// reply. The projection gets `window - reserved`.
    pub reserved: usize,
}

impl Budget {
    pub fn new(window: usize, reserved: usize) -> Self {
        Self { window, reserved }
    }

    pub fn available(&self) -> usize {
        self.window.saturating_sub(self.reserved)
    }
}

impl Default for Budget {
    fn default() -> Self {
        // Sized for a 1M-token window with generous room for a long reply.
        Self::new(1_000_000, 128_000)
    }
}

/// Relative importance of each signal. All scores are unitless; only their
/// ratios matter.
#[derive(Debug, Clone, Copy)]
pub struct Weights {
    /// Score halves every this many seconds of age.
    pub recency_half_life_secs: f64,
    /// Added for a node at the causal frontier.
    pub frontier_bonus: f64,
    /// Added for a challenge — disagreement is the expensive signal to lose.
    pub challenge_bonus: f64,
    /// Added for a summary, which buys a lot of graph per token.
    pub summary_bonus: f64,
    /// Added when the node mentions the viewer or contradicts their work.
    pub self_relevance_bonus: f64,
    /// Multiplier for leases, which are coordination chatter, not content.
    pub lease_scale: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            recency_half_life_secs: 86_400.0 * 3.0,
            frontier_bonus: 2.0,
            challenge_bonus: 3.0,
            summary_bonus: 1.5,
            self_relevance_bonus: 4.0,
            lease_scale: 0.25,
        }
    }
}

/// Everything the projector needs beyond the graph itself.
#[derive(Debug, Clone)]
pub struct ProjectionPolicy {
    pub budget: Budget,
    pub weights: Weights,
    /// The agent doing the reading. Used to boost material aimed at it.
    pub viewer: Option<PublicKey>,
    pub now: Timestamp,
    /// Nodes older than this are eligible for the cacheable stable prefix.
    /// Anything newer stays in the volatile tail.
    pub stable_before: Timestamp,
}

impl ProjectionPolicy {
    pub fn new(now: Timestamp) -> Self {
        Self {
            budget: Budget::default(),
            weights: Weights::default(),
            viewer: None,
            now,
            // One hour of churn stays volatile by default.
            stable_before: Timestamp::from_secs(now.as_secs().saturating_sub(3600)),
        }
    }

    pub fn viewer(mut self, pk: PublicKey) -> Self {
        self.viewer = Some(pk);
        self
    }

    pub fn budget(mut self, b: Budget) -> Self {
        self.budget = b;
        self
    }
}

/// One included node, rendered.
#[derive(Debug, Clone)]
pub struct Segment {
    pub id: EventId,
    pub kind: Kind,
    pub author: PublicKey,
    pub created_at: Timestamp,
    pub score: f64,
    pub tokens: usize,
    pub text: String,
}

/// The result of fitting a DAG into a budget.
#[derive(Debug, Clone, Default)]
pub struct Projection {
    /// Settled material, deterministically ordered. Safe to cache.
    pub stable: Vec<Segment>,
    /// The live frontier. Changes between invocations.
    pub volatile: Vec<Segment>,
    /// Nodes that did not fit, rendered as stubs so nothing disappears
    /// without a trace.
    pub omitted: Vec<(EventId, Kind, PublicKey)>,
    /// Nodes skipped because a summary we included already covers them.
    pub subsumed: usize,
    /// Nodes skipped because a later revision supersedes them.
    pub superseded: usize,
    pub tokens_used: usize,
    pub tokens_available: usize,
}

impl Projection {
    pub fn included(&self) -> usize {
        self.stable.len() + self.volatile.len()
    }
}

fn score(n: &crate::dag::NodeRef, dag: &ContextDag, p: &ProjectionPolicy) -> f64 {
    let w = &p.weights;
    let age = p.now.as_secs().saturating_sub(n.node.created_at.as_secs()) as f64;
    // Exponential recency decay, in [0, 1].
    let mut s = 0.5_f64.powf(age / w.recency_half_life_secs.max(1.0));

    if n.children.is_empty() {
        s += w.frontier_bonus;
    }
    if n.node.kind == KIND_CHALLENGE {
        s += w.challenge_bonus;
    } else if n.node.kind == KIND_SUMMARY {
        s += w.summary_bonus;
    }
    if let Some(me) = p.viewer {
        // Material aimed at this agent: it names us, or it argues with
        // something we wrote. Either way we are the one who has to answer.
        let targets_my_work = n
            .node
            .target()
            .and_then(|t| dag.get(&t))
            .is_some_and(|t| t.node.author == me);
        if targets_my_work || n.node.mentions(&me) {
            s += w.self_relevance_bonus;
        }
    }
    if n.node.kind == KIND_LEASE {
        s *= w.lease_scale;
    }
    s
}

/// Render one node as it appears in a projection. Shared with [`crate::reach`]
/// so that a reach estimate and an actual projection agree on what a node costs.
pub fn render_node(n: &crate::dag::NodeRef) -> String {
    let mut refs: Vec<String> = Vec::new();
    for p in n.node.parents() {
        refs.push(format!("after:{}", short(&p)));
    }
    if let Some(t) = n.node.target() {
        refs.push(format!("re:{}", short(&t)));
    }
    if let Some(s) = n.node.supersedes() {
        refs.push(format!("replaces:{}", short(&s)));
    }
    let subsumed: Vec<String> = n.node.subsumes().map(|i| short(&i)).collect();
    if !subsumed.is_empty() {
        refs.push(format!("covers:[{}]", subsumed.join(" ")));
    }
    let refs = if refs.is_empty() {
        String::new()
    } else {
        format!(" {}", refs.join(" "))
    };
    format!(
        "[{} {} by:{} t:{}{}]\n{}",
        kind::label(n.node.kind),
        short(&n.node.id),
        short_pk(&n.node.author),
        n.node.created_at.as_secs(),
        refs,
        n.node.content.trim()
    )
}

fn short(id: &EventId) -> String {
    id.to_hex()[..8].to_string()
}

fn short_pk(pk: &PublicKey) -> String {
    pk.to_hex()[..8].to_string()
}

/// Fit `dag` into `policy`'s budget.
pub fn project<E: TokenEstimator>(
    dag: &ContextDag,
    policy: &ProjectionPolicy,
    est: &E,
) -> Projection {
    let mut out = Projection {
        tokens_available: policy.budget.available(),
        ..Default::default()
    };

    let superseded = dag.superseded();
    let subsumed = dag.subsumed();

    // Rank everything except the root, which is unconditional.
    let root_id = dag.root().map(|r| r.node.id);
    let mut ranked: Vec<(f64, &crate::dag::NodeRef)> = dag
        .iter()
        .filter(|n| Some(n.node.id) != root_id)
        .map(|n| (score(n, dag, policy), n))
        .collect();
    // Ties broken by id so the ordering is total and reproducible; a
    // non-deterministic prefix would never hit a prompt cache.
    ranked.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.node.id.to_hex().cmp(&b.1.node.id.to_hex()))
    });

    let mut used = 0usize;
    let budget = policy.budget.available();
    let mut accepted: Vec<Segment> = Vec::new();
    let mut accepted_ids: HashSet<EventId> = HashSet::new();

    // The goal statement always goes in first.
    if let Some(root) = dag.root() {
        let text = render_node(root);
        let tokens = est.estimate(&text);
        used += tokens;
        accepted_ids.insert(root.node.id);
        accepted.push(Segment {
            id: root.node.id,
            kind: root.node.kind,
            author: root.node.author,
            created_at: root.node.created_at,
            score: f64::INFINITY,
            tokens,
            text,
        });
    }

    // Summaries are considered before what they cover, so that accepting a
    // summary is what makes its members droppable rather than the reverse.
    for (sc, n) in ranked {
        let id = n.node.id;

        if superseded.contains(&id) {
            out.superseded += 1;
            continue;
        }
        // Covered by a summary we already took?
        if subsumed.get(&id).is_some_and(|s| accepted_ids.contains(s)) {
            out.subsumed += 1;
            continue;
        }
        if n.node.is_expired(policy.now) {
            continue;
        }

        let text = render_node(n);
        let tokens = est.estimate(&text);
        if used + tokens > budget {
            out.omitted.push((id, n.node.kind, n.node.author));
            continue;
        }
        used += tokens;
        accepted_ids.insert(id);
        accepted.push(Segment {
            id,
            kind: n.node.kind,
            author: n.node.author,
            created_at: n.node.created_at,
            score: sc,
            tokens,
            text,
        });
    }

    // A node accepted before the summary that covers it is now redundant.
    let redundant: HashSet<EventId> = subsumed
        .iter()
        .filter(|(member, s)| accepted_ids.contains(*s) && accepted_ids.contains(*member))
        .map(|(member, _)| *member)
        .collect();
    if !redundant.is_empty() {
        accepted.retain(|s| {
            let keep = !redundant.contains(&s.id) || Some(s.id) == root_id;
            if !keep {
                used = used.saturating_sub(s.tokens);
            }
            keep
        });
        out.subsumed += redundant.len();
    }

    // Split into the cacheable prefix and the live tail.
    for seg in accepted {
        let stable = Some(seg.id) == root_id
            || seg.kind == KIND_SUMMARY
            || seg.created_at <= policy.stable_before;
        if stable {
            out.stable.push(seg);
        } else {
            out.volatile.push(seg);
        }
    }
    // Deterministic order inside each half: the prefix must be byte-identical
    // across runs or the cache never hits.
    let by_time = |a: &Segment, b: &Segment| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.to_hex().cmp(&b.id.to_hex()))
    };
    out.stable.sort_by(by_time);
    out.volatile.sort_by(by_time);
    out.tokens_used = used;
    out
}

/// A projection rendered into the two strings an inference call wants.
#[derive(Debug, Clone)]
pub struct Rendered {
    /// Put this early and mark the end of it as a cache breakpoint.
    pub stable_prefix: String,
    /// Put this after the breakpoint.
    pub volatile_tail: String,
}

impl Projection {
    pub fn render(&self) -> Rendered {
        let join = |segs: &[Segment]| {
            segs.iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let mut tail = join(&self.volatile);
        if !self.omitted.is_empty() {
            let stubs: Vec<String> = self
                .omitted
                .iter()
                .map(|(id, k, pk)| {
                    format!("- {} {} by:{}", kind::label(*k), short(id), short_pk(pk))
                })
                .collect();
            tail.push_str(&format!(
                "\n\n[{} node(s) omitted for budget; fetch by id if needed]\n{}",
                self.omitted.len(),
                stubs.join("\n")
            ));
        }
        Rendered {
            stable_prefix: join(&self.stable),
            volatile_tail: tail,
        }
    }
}
