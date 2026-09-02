//! How far into the graph an agent can afford to look.
//!
//! The open problem in the multi-agent literature is when a refinement loop
//! should stop. Our answer is that it is not a policy choice at all — it is a
//! property of the agent. **An agent's context window determines how deep into
//! the causal graph it can reach**, and that depth is its termination
//! condition. A large model reads far back through primary events; a small one
//! reaches only the recent frontier.
//!
//! The consequence is the useful part. When an agent exhausts its reach, the
//! productive move is to publish a `SUMMARY`, which collapses a subgraph to a
//! single node. Every later reader — including models far smaller than the one
//! that wrote it — can then traverse that region at the cost of one event
//! instead of hundreds. Termination produces a public good, and the graph
//! accumulates reusable inference that accommodates its participants' differing
//! limits rather than demanding uniform capability.
//!
//! The risk, recorded honestly: a summary that drops a refutation propagates a
//! false consensus to everyone who later takes that shortcut, and a shortcut is
//! always cheaper to trust than to verify. See `docs/topology.md` §7.

use std::collections::{HashMap, HashSet, VecDeque};

use nostr::event::EventId;

use crate::dag::ContextDag;
use crate::projection::{Budget, TokenEstimator, render_node};

/// What an agent can see, given its budget and the graph as it stands.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reach {
    /// Causal hops reachable back from the frontier. This is the termination
    /// depth: a refinement chain longer than this cannot be held whole.
    pub depth: u32,
    /// Events actually read and paid for.
    pub nodes: usize,
    /// Events of the record accounted for, whether read directly or crossed
    /// via a summary. Exceeds `nodes` exactly when shortcuts were taken.
    pub covered: usize,
    /// Events crossed via a summary rather than read.
    pub shortcuts: usize,
    pub tokens_used: usize,
    pub tokens_available: usize,
    /// Whether the budget ran out before the graph did. False means this agent
    /// can hold the entire history and depth does not bind it.
    pub exhausted: bool,
}

impl Reach {
    /// How much further the summaries in the graph carried this agent than
    /// reading primaries alone would have. 1.0 means no shortcut was taken.
    pub fn leverage(&self) -> f64 {
        if self.nodes == 0 {
            return 1.0;
        }
        self.covered as f64 / self.nodes as f64
    }

    /// Whether an agent can hold a refinement chain of this depth.
    ///
    /// When this is false the agent should summarise rather than continue: it
    /// cannot see the whole argument it would be contributing to, and adding
    /// to an argument you cannot read is how a chain drifts.
    pub fn can_engage(&self, chain_depth: u32) -> bool {
        !self.exhausted || chain_depth <= self.depth
    }
}

/// Walk back from the frontier, spending budget, and report how far we got.
///
/// Expansion substitutes a summary for any event it subsumes, so the walk
/// crosses a summarised region at the cost of one node and continues from the
/// summary's own parents. That substitution is the shortcut.
pub fn reach<E: TokenEstimator>(dag: &ContextDag, budget: Budget, est: &E) -> Reach {
    let available = budget.available();
    let subsumed: HashMap<EventId, EventId> = dag.subsumed();

    let mut out = Reach {
        tokens_available: available,
        ..Default::default()
    };

    // Start at the live edge and walk backwards along causal parents.
    let mut frontier: Vec<EventId> = dag.frontier().iter().map(|n| n.node.id).collect();
    if frontier.is_empty() {
        return out;
    }
    // `charged` is what we actually paid to read; `visited` is what the walk
    // traversed, paid or not.
    let mut charged: HashSet<EventId> = HashSet::new();
    let mut visited: HashSet<EventId> = HashSet::new();
    let mut depth = 0u32;

    while !frontier.is_empty() {
        // Cost the whole level before committing to it. A level is admitted
        // wholly or not at all — a half-read generation of the argument is
        // worse than a shallower complete one.
        let mut level_cost = 0usize;
        let mut level_read = 0usize;
        let mut level_covered = 0usize;
        let mut level_shortcuts = 0usize;
        let mut charged_this_level: Vec<EventId> = Vec::new();
        let mut next: VecDeque<EventId> = VecDeque::new();
        let mut progressed = false;

        for id in &frontier {
            if !visited.insert(*id) {
                continue;
            }
            let Some(node) = dag.get(id) else { continue };
            progressed = true;
            level_covered += 1;

            match subsumed.get(id) {
                // Covered by a summary we hold: pay for that summary once,
                // then cross the whole region it stands for at no cost. This
                // substitution is the shortcut — it is what lets an agent
                // reach past history it could never have afforded to read.
                Some(s) if dag.get(s).is_some() => {
                    level_shortcuts += 1;
                    if !charged.contains(s) && !charged_this_level.contains(s) {
                        let sn = dag.get(s).expect("checked above");
                        level_cost += est.estimate(&render_node(sn));
                        level_read += 1;
                        charged_this_level.push(*s);
                    }
                }
                _ => {
                    if !charged.contains(id) && !charged_this_level.contains(id) {
                        level_cost += est.estimate(&render_node(node));
                        level_read += 1;
                        charged_this_level.push(*id);
                    }
                }
            }
            next.extend(node.node.parents());
        }

        if !progressed {
            break;
        }
        if out.tokens_used + level_cost > available {
            out.exhausted = true;
            break;
        }

        out.tokens_used += level_cost;
        out.nodes += level_read;
        out.covered += level_covered;
        out.shortcuts += level_shortcuts;
        out.depth = depth;
        charged.extend(charged_this_level);

        frontier = next.into_iter().collect();
        depth += 1;
    }

    out
}
