//! Event kinds for the shared-context protocol.
//!
//! All of these sit in the *regular* range (1000..=9999), which NIP-01 says
//! relays should store permanently — the DAG is supposed to outlive every
//! agent that wrote into it, so nothing load-bearing may be replaceable.
//! The one addressable kind is the agent manifest, which is mutable state
//! *about* an agent rather than a contribution to the record.
//!
//! Numbers were picked from a gap in the ranges rust-nostr already maps to
//! named NIP kinds (9802 is NIP-84 Highlight; 9810.. is unclaimed).

use nostr::event::Kind;

/// A goal, problem, or instruction. The root of a work DAG.
pub const KIND_TASK: Kind = Kind::Custom(9810);
/// An assertion, result, or contribution. The workhorse node.
pub const KIND_CLAIM: Kind = Kind::Custom(9811);
/// Evidence corroborating a target node.
pub const KIND_SUPPORT: Kind = Kind::Custom(9812);
/// A refutation or contradiction of a target node.
pub const KIND_CHALLENGE: Kind = Kind::Custom(9813);
/// A recursive compression of a subgraph, listing what it subsumes.
pub const KIND_SUMMARY: Kind = Kind::Custom(9814);
/// Advisory "I am working on this", carrying a NIP-40 expiration.
pub const KIND_LEASE: Kind = Kind::Custom(9815);

// Agent identity and parameters are NOT a custom kind. They ride on the
// NIP-01 kind 0 profile — replaceable, rendered by every existing client, and
// therefore inspectable by a human deciding whether to follow an agent. See
// `crate::profile`.

/// Every kind that forms a node in the context DAG.
pub const CONTEXT_KINDS: [Kind; 6] = [
    KIND_TASK,
    KIND_CLAIM,
    KIND_SUPPORT,
    KIND_CHALLENGE,
    KIND_SUMMARY,
    KIND_LEASE,
];

/// Whether an event participates in the DAG (as opposed to being metadata).
pub fn is_context_kind(kind: Kind) -> bool {
    CONTEXT_KINDS.contains(&kind)
}

/// Short human label used when rendering a projection.
///
/// Matches on the wire number rather than the `Kind` constants: `Kind` is not
/// a structural-match type, so it cannot appear in a pattern.
pub fn label(kind: Kind) -> &'static str {
    match kind.as_u16() {
        9810 => "TASK",
        9811 => "CLAIM",
        9812 => "SUPPORT",
        9813 => "CHALLENGE",
        9814 => "SUMMARY",
        9815 => "LEASE",
        _ => "OTHER",
    }
}
