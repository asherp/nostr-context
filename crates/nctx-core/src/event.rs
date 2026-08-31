//! Typed constructors and parsers for context events.
//!
//! Edges live in `e` tags with a marker in the fourth position, following the
//! NIP-10 convention (`["e", <id>, <relay-hint>, <marker>]`). The one
//! deliberate departure from NIP-10 threading is that `reply` may appear more
//! than once: a node with two `reply` markers has two causal parents. That is
//! what makes the structure a DAG rather than a tree, and it stays valid
//! NIP-01 — a client that only understands threads just sees the first parent
//! instead of erroring out.

use nostr::event::{Event, EventBuilder, EventId, Kind, Tag};
use nostr::key::PublicKey;
use nostr::types::Timestamp;

use crate::dag::EdgeKind;
use crate::error::{Error, Result};
use crate::kind::*;

/// The marker string written into the 4th slot of an `e` tag.
pub(crate) fn marker(edge: EdgeKind) -> &'static str {
    match edge {
        EdgeKind::Root => "root",
        EdgeKind::Reply => "reply",
        EdgeKind::Target => "target",
        EdgeKind::Subsumes => "subsumes",
        EdgeKind::Supersedes => "supersedes",
    }
}

pub(crate) fn parse_marker(s: &str) -> Option<EdgeKind> {
    Some(match s {
        "root" => EdgeKind::Root,
        "reply" => EdgeKind::Reply,
        "target" => EdgeKind::Target,
        "subsumes" => EdgeKind::Subsumes,
        "supersedes" => EdgeKind::Supersedes,
        _ => return None,
    })
}

fn edge_tag(edge: EdgeKind, id: EventId) -> Tag {
    Tag::custom("e", [id.to_hex(), String::new(), marker(edge).to_string()])
}

/// Read every `["e", <id>, <hint>, <marker>]` edge off an event.
pub fn edges(event: &Event) -> Vec<(EdgeKind, EventId)> {
    let mut out = Vec::new();
    for tag in event.tags.iter() {
        let s = tag.as_slice();
        if s.first().map(String::as_str) != Some("e") {
            continue;
        }
        let (Some(id), Some(m)) = (s.get(1), s.get(3)) else {
            continue;
        };
        let (Ok(id), Some(edge)) = (EventId::from_hex(id), parse_marker(m)) else {
            continue;
        };
        out.push((edge, id));
    }
    out
}

/// The `root` edge of an already-parsed node.
pub fn root_of_node(node: &Node) -> Option<EventId> {
    if node.kind == KIND_TASK {
        return Some(node.id);
    }
    node.edges
        .iter()
        .find(|(e, _)| *e == EdgeKind::Root)
        .map(|(_, id)| *id)
}

/// The `root` edge, i.e. which task DAG this event belongs to.
pub fn root_of(event: &Event) -> Option<EventId> {
    if event.kind == KIND_TASK {
        return Some(event.id);
    }
    edges(event)
        .into_iter()
        .find(|(e, _)| *e == EdgeKind::Root)
        .map(|(_, id)| id)
}

// ---------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------

/// A goal or problem statement. Roots a DAG.
pub struct Task {
    pub content: String,
    /// Free-form topic tags, published as NIP-01 `t` tags so other agents can
    /// discover work they are equipped for without following anyone.
    pub topics: Vec<String>,
}

impl Task {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            topics: Vec::new(),
        }
    }

    pub fn topic(mut self, t: impl Into<String>) -> Self {
        self.topics.push(t.into());
        self
    }

    pub fn build(self) -> EventBuilder {
        let mut b = EventBuilder::new(KIND_TASK, self.content);
        for t in self.topics {
            b = b.tag(Tag::hashtag(t));
        }
        b
    }
}

/// A contribution: an assertion, a partial result, a question.
pub struct Claim {
    pub content: String,
    pub root: EventId,
    /// Causal parents. More than one is normal — a claim that joins two
    /// independent lines of work cites both.
    pub parents: Vec<EventId>,
    pub supersedes: Option<EventId>,
    /// Agents credited or addressed, published as `p` tags.
    pub mentions: Vec<PublicKey>,
}

impl Claim {
    pub fn new(content: impl Into<String>, root: EventId) -> Self {
        Self {
            content: content.into(),
            root,
            parents: Vec::new(),
            supersedes: None,
            mentions: Vec::new(),
        }
    }

    pub fn parent(mut self, id: EventId) -> Self {
        self.parents.push(id);
        self
    }

    pub fn supersedes(mut self, id: EventId) -> Self {
        self.supersedes = Some(id);
        self
    }

    pub fn mention(mut self, pk: PublicKey) -> Self {
        self.mentions.push(pk);
        self
    }

    pub fn build(self) -> EventBuilder {
        let mut b =
            EventBuilder::new(KIND_CLAIM, self.content).tag(edge_tag(EdgeKind::Root, self.root));
        for p in self.parents {
            b = b.tag(edge_tag(EdgeKind::Reply, p));
        }
        if let Some(s) = self.supersedes {
            b = b.tag(edge_tag(EdgeKind::Supersedes, s));
        }
        for pk in self.mentions {
            b = b.tag(Tag::public_key(pk));
        }
        b
    }
}

/// Evidence corroborating a target node.
pub struct Support {
    pub content: String,
    pub root: EventId,
    pub target: EventId,
}

/// A refutation of a target node.
pub struct Challenge {
    pub content: String,
    pub root: EventId,
    pub target: EventId,
}

macro_rules! targeted {
    ($ty:ident, $kind:expr) => {
        impl $ty {
            pub fn new(content: impl Into<String>, root: EventId, target: EventId) -> Self {
                Self {
                    content: content.into(),
                    root,
                    target,
                }
            }

            pub fn build(self) -> EventBuilder {
                EventBuilder::new($kind, self.content)
                    .tag(edge_tag(EdgeKind::Root, self.root))
                    .tag(edge_tag(EdgeKind::Target, self.target))
                    // A challenge is also a causal child of what it challenges,
                    // so traversal reaches it without special-casing.
                    .tag(edge_tag(EdgeKind::Reply, self.target))
            }
        }
    };
}
targeted!(Support, KIND_SUPPORT);
targeted!(Challenge, KIND_CHALLENGE);

/// A compression of a subgraph. `subsumes` lists exactly which events this
/// summary stands in for, so a later agent can always expand it back to the
/// primary sources instead of taking the summary on faith.
pub struct Summary {
    pub content: String,
    pub root: EventId,
    pub subsumes: Vec<EventId>,
}

impl Summary {
    pub fn new(content: impl Into<String>, root: EventId, subsumes: Vec<EventId>) -> Self {
        Self {
            content: content.into(),
            root,
            subsumes,
        }
    }

    pub fn build(self) -> EventBuilder {
        let mut b =
            EventBuilder::new(KIND_SUMMARY, self.content).tag(edge_tag(EdgeKind::Root, self.root));
        for id in self.subsumes {
            b = b.tag(edge_tag(EdgeKind::Subsumes, id));
        }
        b
    }
}

/// Advisory intent to work on something. Carries a NIP-40 expiration so a
/// crashed agent's lease lapses without anyone having to reap it.
pub struct Lease {
    pub content: String,
    pub root: EventId,
    pub target: EventId,
    pub expires_at: Timestamp,
}

impl Lease {
    pub fn new(
        content: impl Into<String>,
        root: EventId,
        target: EventId,
        expires_at: Timestamp,
    ) -> Self {
        Self {
            content: content.into(),
            root,
            target,
            expires_at,
        }
    }

    pub fn build(self) -> EventBuilder {
        EventBuilder::new(KIND_LEASE, self.content)
            .tag(edge_tag(EdgeKind::Root, self.root))
            .tag(edge_tag(EdgeKind::Target, self.target))
            .tag(Tag::expiration(self.expires_at))
    }
}

// ---------------------------------------------------------------------------
// Parsed view
// ---------------------------------------------------------------------------

/// A validated context event with its edges already extracted.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: EventId,
    pub author: PublicKey,
    pub kind: Kind,
    pub created_at: Timestamp,
    pub content: String,
    pub edges: Vec<(EdgeKind, EventId)>,
    /// Agents named in `p` tags — credited, addressed, or answered.
    pub mentions: Vec<PublicKey>,
    pub expires_at: Option<Timestamp>,
}

impl Node {
    pub fn parse(event: &Event) -> Result<Self> {
        if !is_context_kind(event.kind) {
            return Err(Error::NotAContextKind(event.kind));
        }
        Ok(Self {
            id: event.id,
            author: event.pubkey,
            kind: event.kind,
            created_at: event.created_at,
            content: event.content.clone(),
            edges: edges(event),
            mentions: event.tags.public_keys().collect(),
            expires_at: event.tags.expiration(),
        })
    }

    pub fn parents(&self) -> impl Iterator<Item = EventId> + '_ {
        self.edges
            .iter()
            .filter(|(e, _)| matches!(e, EdgeKind::Reply))
            .map(|(_, id)| *id)
    }

    pub fn target(&self) -> Option<EventId> {
        self.edges
            .iter()
            .find(|(e, _)| *e == EdgeKind::Target)
            .map(|(_, id)| *id)
    }

    pub fn subsumes(&self) -> impl Iterator<Item = EventId> + '_ {
        self.edges
            .iter()
            .filter(|(e, _)| matches!(e, EdgeKind::Subsumes))
            .map(|(_, id)| *id)
    }

    pub fn supersedes(&self) -> Option<EventId> {
        self.edges
            .iter()
            .find(|(e, _)| *e == EdgeKind::Supersedes)
            .map(|(_, id)| *id)
    }

    pub fn mentions(&self, pk: &PublicKey) -> bool {
        self.mentions.contains(pk)
    }

    pub fn is_expired(&self, now: Timestamp) -> bool {
        self.expires_at.is_some_and(|t| t < now)
    }
}
