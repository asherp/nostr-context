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
use std::num::NonZeroUsize;
use std::time::Duration;

use nostr::event::{Event, EventId, Kind};
use nostr::filter::Filter;
use nostr::key::{Keys, PublicKey};
use nostr_gossip_memory::store::NostrGossipMemory;
use nostr_sdk::prelude::*;

use nctx_core::kind::{CONTEXT_KINDS, KIND_TASK};

use crate::watch::ListenMode;

/// Select the process-level TLS provider.
///
/// `rustls` refuses to guess when it cannot infer a single provider from
/// crate features, and panics inside the connection task rather than at
/// startup — so the failure surfaces as a dead relay connection, not a
/// config error. Installing it explicitly here makes the choice deliberate
/// and idempotent: a second call, or a binary that already installed one,
/// is a no-op rather than an error.
fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub struct Net {
    client: Client,
}

impl Net {
    /// Connect to `relays`, sharing `db` as the client's local store so that
    /// anything arriving over the wire lands on disk automatically.
    ///
    /// Gossip (NIP-65) is enabled, which matters for follow-based
    /// subscription: the agents you follow announce where they write, and
    /// without outbox routing you would only ever hear the ones that happen
    /// to share a relay with you.
    pub async fn connect<D>(
        relays: &[String],
        db: D,
        connect_timeout: Duration,
    ) -> anyhow::Result<Self>
    where
        D: IntoNostrDatabase,
    {
        ensure_crypto_provider();
        let client = Client::builder()
            .database(db)
            // Bounded: an agent that follows many others should not let
            // relay-hint bookkeeping grow without limit.
            .gossip(NostrGossipMemory::bounded(
                NonZeroUsize::new(4096).expect("nonzero"),
            ))
            .build();
        for url in relays {
            client.add_relay(url.as_str()).await?;
        }
        // `connect` spawns the connection tasks and returns; it does not wait
        // for a socket. Publishing straight after it races the handshake and
        // every relay reports "not connected".
        client.connect().and_wait(connect_timeout).await;

        let ready = client
            .relays()
            .await
            .values()
            .filter(|r| r.status().is_connected())
            .count();
        if ready == 0 {
            anyhow::bail!(
                "connected to none of the {} configured relay(s) within {:?}",
                relays.len(),
                connect_timeout
            );
        }
        tracing::info!(ready, configured = relays.len(), "relays connected");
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
    ///
    /// Relay acknowledgements are checked rather than discarded. A relay is
    /// free to reject an event — unknown kind, rate limit, paid-relay policy —
    /// and it says so in an `OK: false` rather than by dropping the
    /// connection. Ignoring that turns "every relay refused this" into a
    /// silent success and an event that exists only on your own disk.
    pub async fn publish(&self, keys: &Keys, builder: EventBuilder) -> anyhow::Result<Event> {
        let event = builder.finalize(keys)?;
        let output = self.client.send_event(&event).await?;

        for (relay, err) in &output.failed {
            tracing::warn!(%relay, reason = %err, "relay rejected event");
        }
        if output.success.is_empty() {
            anyhow::bail!(
                "no relay accepted {}: {}",
                event.id.to_hex(),
                if output.failed.is_empty() {
                    "no relay responded".to_string()
                } else {
                    output
                        .failed
                        .iter()
                        .map(|(r, e)| format!("{r}: {e}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            );
        }
        tracing::debug!(
            id = %event.id.to_hex(),
            accepted = output.success.len(),
            rejected = output.failed.len(),
            "published"
        );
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

    /// Watch a DAG for new contributions.
    pub async fn watch_dag(&self, root: EventId) -> anyhow::Result<SubscriptionId> {
        let filter = Filter::new()
            .kinds(CONTEXT_KINDS.to_vec())
            .event(root)
            .since(Timestamp::now());
        Ok(self.client.subscribe(filter).await?.value)
    }

    /// Subscribe according to a [`ListenMode`].
    ///
    /// The filters differ in kind, not degree:
    ///
    /// * **Whitelist** filters by `authors` and nothing else. There is no
    ///   `#p` clause, so a key not on the list cannot reach this agent even
    ///   by naming it. An agent taking direction from one orchestrator should
    ///   not be steerable by anyone who learned its pubkey.
    /// * **Open** filters by root instead of by author, so any participant
    ///   may answer the question — which is the whole point, and also why it
    ///   wants a rate floor.
    ///
    /// `since` should come from the newest event already in the local
    /// replica, so a restart neither replays the graph nor leaves a gap.
    pub async fn watch(
        &self,
        mode: &ListenMode,
        since: Timestamp,
    ) -> anyhow::Result<SubscriptionId> {
        let filter = match mode {
            ListenMode::Whitelist(keys) => {
                if keys.is_empty() {
                    anyhow::bail!(
                        "whitelist mode with an empty list would subscribe to nothing; \
                         pass at least one key, or use open mode"
                    );
                }
                Filter::new()
                    .kinds(CONTEXT_KINDS.to_vec())
                    .authors(keys.iter().copied())
                    .since(since)
            }
            ListenMode::Open { root } => Filter::new()
                .kinds(CONTEXT_KINDS.to_vec())
                .event(*root)
                .since(since),
        };
        Ok(self.client.subscribe(filter).await?.value)
    }

    /// The live notification stream. `ClientNotification::Event` fires once
    /// per event on first sight and excludes events this client published, so
    /// cross-relay duplicates and self-echo are already handled here.
    pub fn notifications(
        &self,
    ) -> std::pin::Pin<Box<dyn futures_util::Stream<Item = ClientNotification> + Send>> {
        self.client.notifications()
    }

    /// The newest context event we hold, for resuming a subscription without
    /// replaying everything or leaving a gap.
    pub async fn resume_from(store_newest: Option<Timestamp>) -> Timestamp {
        store_newest.unwrap_or_else(Timestamp::now)
    }
}
