//! One cycle of an agent's life.
//!
//! The shape of this loop is the whole argument. An agent does not own a
//! conversation and does not hold state between cycles. It wakes, pulls
//! whatever the graph currently says, decides what it can afford to read,
//! contributes one signed event, and is free to die. Everything it knew is
//! either in the graph or was never worth keeping.

use std::time::Duration;

use nostr::event::{Event, EventId};
use nostr::key::Keys;
use nostr::types::Timestamp;

use nctx_core::{
    Budget, CharRatio, ContextDag, Projection, ProjectionPolicy, TokenEstimator, event::Claim,
    projection,
};

use crate::net::Net;
use crate::reasoner::{Contribution, Reasoner};
use crate::store::Store;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// The task DAG this agent is working in.
    pub root: EventId,
    /// Model context window and how much to hold back for the reply.
    pub budget: Budget,
    /// Prepended to every request. Describes the protocol, not the task —
    /// the task comes from the graph.
    pub system: String,
    pub network_timeout: Duration,
    /// Refuse to spend an inference call if the graph has not moved since the
    /// last cycle.
    pub skip_if_unchanged: bool,
}

impl AgentConfig {
    pub fn new(root: EventId) -> Self {
        Self {
            root,
            budget: Budget::default(),
            system: DEFAULT_SYSTEM.to_string(),
            network_timeout: Duration::from_secs(20),
            skip_if_unchanged: true,
        }
    }
}

pub const DEFAULT_SYSTEM: &str = "\
You are one agent among several working on a shared, append-only record of a problem. \
The record is a causal graph of signed events; you are reading a projection of it that \
was chosen to fit your context window.

Each entry is headed by its kind, a short event id, its author, and its causal references \
(`after:` for parents, `re:` for what it responds to, `replaces:` for a revision it \
supersedes, `covers:` for what a summary stands in for). Entries marked as omitted exist \
but did not fit; treat them as known unknowns rather than as absent.

You are not the only participant and you do not own the conversation. Contribute one thing:
- a CLAIM that advances the work,
- a CHALLENGE if you can identify a specific error in someone's reasoning,
- a SUPPORT if you can supply evidence for an existing claim,
- or a SUMMARY if a settled subgraph can be compressed without losing what it established.

State which existing events you are responding to by their short ids. Prefer a precise, \
checkable contribution over a broad one. If you cannot improve on the record, say so \
plainly rather than restating it — a redundant event costs every future reader.";

/// What one cycle did.
#[derive(Debug)]
pub struct Cycle {
    pub fetched: usize,
    pub dag_size: usize,
    pub projection: Projection,
    pub contribution: Option<Contribution>,
    pub published: Option<Event>,
}

pub struct Agent<'a, R: Reasoner> {
    keys: &'a Keys,
    store: &'a Store,
    net: Option<&'a Net>,
    reasoner: &'a R,
    config: AgentConfig,
}

impl<'a, R: Reasoner> Agent<'a, R> {
    pub fn new(keys: &'a Keys, store: &'a Store, reasoner: &'a R, config: AgentConfig) -> Self {
        Self {
            keys,
            store,
            net: None,
            reasoner,
            config,
        }
    }

    pub fn with_net(mut self, net: &'a Net) -> Self {
        self.net = Some(net);
        self
    }

    /// Wake, read, think, sign, publish, forget.
    pub async fn cycle(&self) -> anyhow::Result<Cycle> {
        // 1. Catch up with the network. Skipped when running offline, which
        //    is how the CLI exercises the loop against a local replica.
        let mut fetched = 0;
        if let Some(net) = self.net {
            let events = net
                .fetch_dag(self.config.root, self.config.network_timeout)
                .await?;
            fetched = self.store.save_all(&events).await?;
        }

        // 2. Rebuild the graph from the replica.
        let dag: ContextDag = self.store.load_dag(self.config.root).await?;
        let dag_size = dag.len();

        // 3. Decide what we can afford to look at.
        let now = Timestamp::now();
        let policy = ProjectionPolicy::new(now)
            .viewer(self.keys.public_key())
            .budget(self.config.budget);
        let projection = projection::project(&dag, &policy, &CharRatio::default());

        if self.config.skip_if_unchanged && fetched == 0 && self.net.is_some() {
            tracing::info!("graph unchanged; skipping inference");
            return Ok(Cycle {
                fetched,
                dag_size,
                projection,
                contribution: None,
                published: None,
            });
        }

        // 4. Think.
        let rendered = projection.render();
        let contribution = self.reasoner.reason(&self.config.system, &rendered).await?;
        tracing::info!(
            input = contribution.usage.input_tokens,
            cache_read = contribution.usage.cache_read_input_tokens,
            output = contribution.usage.output_tokens,
            "inference complete"
        );

        // 5. Sign it and put it back. The frontier is the natural set of
        //    causal parents: we read it, so we are downstream of it.
        let parents: Vec<EventId> = dag.frontier().iter().take(4).map(|n| n.node.id).collect();

        let mut claim = Claim::new(contribution.text.clone(), self.config.root);
        for p in parents {
            claim = claim.parent(p);
        }

        let published = match self.net {
            Some(net) => {
                let e = net.publish(self.keys, claim.build()).await?;
                self.store.save(&e).await?;
                Some(e)
            }
            None => {
                // Offline: still sign and store, so the contribution can be
                // rebroadcast later. The signature is what makes it portable.
                let e = nostr::event::FinalizeEvent::finalize(claim.build(), self.keys)?;
                self.store.save(&e).await?;
                Some(e)
            }
        };

        Ok(Cycle {
            fetched,
            dag_size,
            projection,
            contribution: Some(contribution),
            published,
        })
    }
}

/// Reconcile the token estimator against the provider's real count, so the
/// next cycle's budget is based on measurement rather than a heuristic.
pub async fn calibrate<R: Reasoner, E: TokenEstimator>(
    reasoner: &R,
    est: &E,
    system: &str,
    projection: &Projection,
) -> anyhow::Result<Option<f64>> {
    let rendered = projection.render();
    let Some(actual) = reasoner.count_tokens(system, &rendered).await? else {
        return Ok(None);
    };
    let guessed = est.estimate(&rendered.stable_prefix) + est.estimate(&rendered.volatile_tail);
    if guessed == 0 {
        return Ok(None);
    }
    Ok(Some(actual as f64 / guessed as f64))
}
