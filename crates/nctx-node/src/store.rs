//! Local persistence.
//!
//! Every agent keeps its own copy of the graph. This is not a cache in front
//! of a source of truth — there is no source of truth. It is one replica
//! among many, and the only thing that makes replicas agree is that event ids
//! are content hashes.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use nostr::event::{Event, EventId};
use nostr::filter::Filter;
use nostr_lmdb::NostrLmdb;
use nostr_sdk::prelude::NostrDatabase;

use nctx_core::kind::CONTEXT_KINDS;
use nctx_core::{ContextDag, event::Node};

/// An LMDB-backed replica of the shared graph.
#[derive(Debug)]
pub struct Store {
    db: Arc<NostrLmdb>,
}

impl Store {
    pub async fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Ok(Self {
            db: Arc::new(NostrLmdb::open(path).await?),
        })
    }

    /// A shared handle to the same store, for handing to a relay client so
    /// that events arriving over the wire land on disk without a second copy.
    pub fn handle(&self) -> Arc<NostrLmdb> {
        Arc::clone(&self.db)
    }

    /// Persist an event. Verification is the caller's job — by the time an
    /// event reaches here it must already have a checked signature, which is
    /// what `nostr-sdk` guarantees for anything arriving from a relay.
    pub async fn save(&self, event: &Event) -> anyhow::Result<()> {
        self.db.save_event(event).await?;
        Ok(())
    }

    pub async fn save_all(&self, events: &BTreeSet<Event>) -> anyhow::Result<usize> {
        let mut n = 0;
        for e in events {
            if self.db.save_event(e).await?.is_success() {
                n += 1;
            }
        }
        Ok(n)
    }

    pub async fn query(&self, filter: Filter) -> anyhow::Result<BTreeSet<Event>> {
        Ok(self.db.query(filter).await?)
    }

    pub async fn get(&self, id: &EventId) -> anyhow::Result<Option<Event>> {
        Ok(self.db.event_by_id(id).await?)
    }

    /// Load every context event belonging to one task root.
    ///
    /// Membership is by the `root` edge, which we index as an `e` tag, so
    /// this is a single relay-shaped query rather than a graph walk.
    pub async fn load_dag(&self, root: EventId) -> anyhow::Result<ContextDag> {
        let members = self
            .db
            .query(Filter::new().kinds(CONTEXT_KINDS.to_vec()).event(root))
            .await?;

        let mut dag = ContextDag::new();
        if let Some(root_event) = self.get(&root).await?
            && let Ok(node) = Node::parse(&root_event)
        {
            dag.insert(node);
        }
        for e in &members {
            if let Ok(node) = Node::parse(e) {
                dag.insert(node);
            }
        }
        dag.set_root(root);
        dag.recompute();
        Ok(dag)
    }

    /// All task roots we know about.
    pub async fn tasks(&self) -> anyhow::Result<BTreeSet<Event>> {
        Ok(self
            .db
            .query(Filter::new().kind(nctx_core::KIND_TASK))
            .await?)
    }
}
