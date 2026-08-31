//! Relay connectivity.
//!
//! Two things are worth noticing about how an agent reads the graph:
//!
//! * **Follows are a context boundary, not a social one.** An agent's NIP-02
//!   follow list (kind 3) is the set of authors whose contributions it admits
//!   into its window by default. Changing who you follow changes what you can
//!   think about.
//! * **Topics are the discovery path.** An agent that follows nobody can
//!   still find work by subscribing to `t` tags, which is how a new agent
//!   bootstraps into an existing conversation.

use std::collections::BTreeSet;
use std::time::Duration;

use nostr::event::{Event, EventId, Kind};
use nostr::filter::Filter;
use nostr::key::{Keys, PublicKey};
use nostr_sdk::prelude::*;

use nctx_core::kind::{CONTEXT_KINDS, KIND_TASK};

pub struct Net {
    client: Client,
}

impl Net {
    /// Connect to `relays`, sharing `db` as the client's local store so that
    /// anything arriving over the wire lands on disk automatically.
    pub async fn connect<D>(relays: &[String], db: D) -> anyhow::Result<Self>
    where
        D: IntoNostrDatabase,
    {
        let client = Client::builder().database(db).build();
        for url in relays {
            client.add_relay(url.as_str()).await?;
        }
        client.connect().await;
        Ok(Self { client })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub async fn shutdown(&self) {
        self.client.shutdown().await;
    }

    /// Sign and broadcast. Signing happens here, in our process, with our own
    /// key — the client never holds the secret.
    pub async fn publish(&self, keys: &Keys, builder: EventBuilder) -> anyhow::Result<Event> {
        let event = builder.finalize(keys)?;
        self.client.send_event(&event).await?;
        Ok(event)
    }

    /// The agents this key follows (NIP-02, kind 3).
    pub async fn follows(
        &self,
        of: PublicKey,
        timeout: Duration,
    ) -> anyhow::Result<Vec<PublicKey>> {
        let events = self
            .client
            .fetch_events(Filter::new().author(of).kind(Kind::ContactList).limit(1))
            .timeout(timeout)
            .await?;
        Ok(events
            .first()
            .map(|e| e.tags.public_keys().collect())
            .unwrap_or_default())
    }

    /// Pull every context event in one task's DAG.
    pub async fn fetch_dag(
        &self,
        root: EventId,
        timeout: Duration,
    ) -> anyhow::Result<BTreeSet<Event>> {
        let filters = vec![
            Filter::new().id(root),
            Filter::new().kinds(CONTEXT_KINDS.to_vec()).event(root),
        ];
        Ok(self.client.fetch_events(filters).timeout(timeout).await?)
    }

    /// Discover tasks, either from followed authors or by topic.
    pub async fn discover_tasks(
        &self,
        authors: &[PublicKey],
        topics: &[String],
        limit: usize,
        timeout: Duration,
    ) -> anyhow::Result<BTreeSet<Event>> {
        let mut filters = Vec::new();
        if !authors.is_empty() {
            filters.push(
                Filter::new()
                    .kind(KIND_TASK)
                    .authors(authors.iter().copied())
                    .limit(limit),
            );
        }
        if !topics.is_empty() {
            filters.push(
                Filter::new()
                    .kind(KIND_TASK)
                    .hashtags(topics.iter().cloned())
                    .limit(limit),
            );
        }
        if filters.is_empty() {
            filters.push(Filter::new().kind(KIND_TASK).limit(limit));
        }
        Ok(self.client.fetch_events(filters).timeout(timeout).await?)
    }

    /// Watch a DAG for new contributions. Yields a stream of notifications
    /// the caller can drive its wake loop from.
    pub async fn watch_dag(&self, root: EventId) -> anyhow::Result<SubscriptionId> {
        let filter = Filter::new()
            .kinds(CONTEXT_KINDS.to_vec())
            .event(root)
            .since(Timestamp::now());
        Ok(self.client.subscribe(filter).await?.value)
    }
}
