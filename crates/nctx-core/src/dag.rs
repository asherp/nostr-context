//! The causal DAG.
//!
//! There is no global ordering here and none is wanted. `created_at` is a
//! self-reported wall clock from an untrusted signer; it is a ranking hint,
//! never a happens-before relation. Causality comes only from edges: if B
//! cites A, then A existed when B was written, because A's id is a hash of
//! A's content. Everything else is genuinely concurrent.

use std::collections::{HashMap, HashSet, VecDeque};

use nostr::event::{Event, EventId, Kind};
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::event::Node;
use crate::kind::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EdgeKind {
    /// Which task DAG this node belongs to.
    Root,
    /// A causal parent. May repeat — that is what makes this a DAG.
    Reply,
    /// The node a support/challenge/lease is about.
    Target,
    /// An event this summary compresses.
    Subsumes,
    /// An earlier node by (conventionally) the same author that this replaces.
    Supersedes,
}

#[derive(Debug, Clone, Copy)]
pub struct Edge {
    pub kind: EdgeKind,
    pub from: EventId,
    pub to: EventId,
}

/// A node plus the parts of its neighbourhood we precomputed.
#[derive(Debug, Clone)]
pub struct NodeRef {
    pub node: Node,
    /// Nodes that cite this one.
    pub children: Vec<EventId>,
    /// Depth from the root along the shortest causal path. Roots are 0.
    pub depth: u32,
}

/// An in-memory view over a set of context events.
///
/// Construction is tolerant: an edge pointing at an event we do not have is
/// kept as a dangling reference rather than dropped, because in a partially
/// replicated system "I have not fetched that yet" is the normal case and is
/// different from "that does not exist".
#[derive(Debug, Default, Clone)]
pub struct ContextDag {
    nodes: HashMap<EventId, NodeRef>,
    root: Option<EventId>,
    /// Edges whose target we do not hold locally.
    dangling: Vec<Edge>,
}

impl ContextDag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from raw events, ignoring anything that is not a context kind.
    pub fn from_events<'a, I>(events: I) -> Self
    where
        I: IntoIterator<Item = &'a Event>,
    {
        let mut dag = Self::new();
        for e in events {
            if let Ok(node) = Node::parse(e) {
                dag.insert(node);
            }
        }
        dag.recompute();
        dag
    }

    /// Add a node. Call [`ContextDag::recompute`] after a batch of inserts.
    pub fn insert(&mut self, node: Node) {
        if node.kind == KIND_TASK && self.root.is_none() {
            self.root = Some(node.id);
        }
        self.nodes.insert(
            node.id,
            NodeRef {
                node,
                children: Vec::new(),
                depth: u32::MAX,
            },
        );
    }

    /// Recompute child lists and depths. Idempotent.
    pub fn recompute(&mut self) {
        self.dangling.clear();
        for n in self.nodes.values_mut() {
            n.children.clear();
            n.depth = u32::MAX;
        }

        // Child lists, and note edges we cannot resolve.
        let mut links: Vec<Edge> = Vec::new();
        for nref in self.nodes.values() {
            for &(kind, to) in &nref.node.edges {
                links.push(Edge {
                    kind,
                    from: nref.node.id,
                    to,
                });
            }
        }
        for edge in links {
            match self.nodes.get_mut(&edge.to) {
                Some(parent) if edge.kind == EdgeKind::Reply => {
                    parent.children.push(edge.from);
                }
                Some(_) => {}
                None => self.dangling.push(edge),
            }
        }

        // BFS from the root gives shortest-path depth.
        if let Some(root) = self.root {
            let mut queue = VecDeque::from([(root, 0u32)]);
            let mut seen = HashSet::new();
            while let Some((id, d)) = queue.pop_front() {
                if !seen.insert(id) {
                    continue;
                }
                let Some(n) = self.nodes.get_mut(&id) else {
                    continue;
                };
                n.depth = n.depth.min(d);
                for c in n.children.clone() {
                    queue.push_back((c, d + 1));
                }
            }
        }
    }

    pub fn root(&self) -> Option<&NodeRef> {
        self.root.and_then(|id| self.nodes.get(&id))
    }

    pub fn set_root(&mut self, id: EventId) {
        self.root = Some(id);
    }

    pub fn get(&self, id: &EventId) -> Option<&NodeRef> {
        self.nodes.get(id)
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &NodeRef> {
        self.nodes.values()
    }

    /// Edges pointing at events we do not hold. An agent syncs these to
    /// deepen its view of the graph.
    pub fn dangling(&self) -> &[Edge] {
        &self.dangling
    }

    /// Nodes nothing else cites — the live edge of the work.
    pub fn frontier(&self) -> Vec<&NodeRef> {
        let mut v: Vec<&NodeRef> = self
            .nodes
            .values()
            .filter(|n| n.children.is_empty())
            .collect();
        v.sort_by_key(|n| std::cmp::Reverse(n.node.created_at));
        v
    }

    /// Ids superseded by some node we hold. These are still part of the
    /// record — they are just not the current statement of their claim.
    pub fn superseded(&self) -> HashSet<EventId> {
        self.nodes
            .values()
            .filter_map(|n| n.node.supersedes())
            .collect()
    }

    /// Ids covered by some summary we hold, mapped to the summarising event.
    pub fn subsumed(&self) -> HashMap<EventId, EventId> {
        let mut m = HashMap::new();
        for n in self.nodes.values().filter(|n| n.node.kind == KIND_SUMMARY) {
            for id in n.node.subsumes() {
                m.insert(id, n.node.id);
            }
        }
        m
    }

    /// Unexpired leases, as `(target, holder)`. Used for the polite half of
    /// coordination: an agent that sees a fresh lease on a subproblem usually
    /// picks a different one. Races are tolerated, not prevented.
    pub fn active_leases(&self, now: Timestamp) -> Vec<(EventId, PublicKey)> {
        self.nodes
            .values()
            .filter(|n| n.node.kind == KIND_LEASE && !n.node.is_expired(now))
            .filter_map(|n| n.node.target().map(|t| (t, n.node.author)))
            .collect()
    }

    /// Every node reachable from `id` by following child edges.
    pub fn descendants(&self, id: &EventId) -> Vec<&NodeRef> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([*id]);
        while let Some(cur) = queue.pop_front() {
            if !seen.insert(cur) {
                continue;
            }
            let Some(n) = self.nodes.get(&cur) else {
                continue;
            };
            if cur != *id {
                out.push(n);
            }
            queue.extend(n.children.iter().copied());
        }
        out
    }

    /// Counts by kind, for status output.
    pub fn census(&self) -> Vec<(Kind, usize)> {
        let mut m: HashMap<Kind, usize> = HashMap::new();
        for n in self.nodes.values() {
            *m.entry(n.node.kind).or_default() += 1;
        }
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by_key(|(k, _)| k.as_u16());
        v
    }
}
