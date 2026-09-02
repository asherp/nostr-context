//! Protocol and context-construction primitives for `nostr-context`.
//!
//! This crate is deliberately free of I/O. It knows how to *interpret* a set
//! of Nostr events as a causal DAG and how to *project* that DAG into a
//! bounded context window. Fetching the events is somebody else's job (see
//! `nctx-node`), which is what makes the interesting logic testable without a
//! relay.

pub mod audit;
pub mod dag;
pub mod error;
pub mod event;
pub mod kind;
pub mod profile;
pub mod projection;
pub mod reach;
pub mod trust;

pub use audit::{Attributed, Confidence, Finding, audit};
pub use dag::{ContextDag, Edge, EdgeKind, NodeRef};
pub use error::{Error, Result};
pub use event::{Challenge, Claim, Lease, Node, Summary, Support, Task};
pub use kind::{
    KIND_CHALLENGE, KIND_CLAIM, KIND_LEASE, KIND_SUMMARY, KIND_SUPPORT, KIND_TASK, is_context_kind,
};
pub use profile::AgentProfile;
pub use projection::{
    Budget, CharRatio, Projection, ProjectionPolicy, Rendered, Segment, TokenEstimator, Weights,
};
pub use reach::{Reach, reach};
pub use trust::{Blocklist, TrustPolicy};
