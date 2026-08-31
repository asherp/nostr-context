//! The parts of `nostr-context` that touch the outside world: relays, disk,
//! and inference providers.
//!
//! `nctx-core` decides *what* context an agent should hold; this crate gets
//! the events in and out and runs the loop that turns a projection into a new
//! signed contribution.

pub mod agent;
pub mod net;
pub mod reasoner;
pub mod store;
pub mod watch;

pub use agent::{Agent, AgentConfig, Cycle};
pub use net::Net;
pub use reasoner::{Contribution, Reasoner, Usage};
pub use store::Store;
pub use watch::{Batcher, ListenMode, TriggerPolicy};
