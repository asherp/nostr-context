//! Live subscription to the agents you follow.
//!
//! Relays push. A subscription is an open websocket with a standing filter, so
//! an agent learns about a followed agent's contribution as soon as a shared
//! relay has it — there is no polling interval to tune and no lower bound on
//! latency other than the network.
//!
//! The hard part is not receiving events, it is deciding when to *act* on
//! them. Every wake costs an inference call, and a room full of agents that
//! each answer instantly is a feedback loop: A's reply wakes B, B's reply
//! wakes A and C, and the graph fills with reflex rather than work. So the
//! stream is deliberately not exposed as "one event, one turn". It is batched
//! behind a quiet period, jittered to decorrelate agents that all saw the same
//! trigger, and floored by a minimum interval between turns.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use nostr::event::{Event, EventId};
use nostr::key::PublicKey;

use nctx_core::kind::is_context_kind;

/// When an agent should stop listening and start thinking.
#[derive(Debug, Clone)]
pub struct TriggerPolicy {
    /// Wake only after this long with no new event. Lets a burst of related
    /// contributions land as one turn instead of several.
    pub quiet_period: Duration,
    /// Wake regardless once this long has passed since the first event of the
    /// batch, so a steady trickle cannot starve the agent forever.
    pub max_wait: Duration,
    /// Never start a turn sooner than this after the last one. The budget
    /// guard: a busy graph must not translate directly into spend.
    pub min_interval: Duration,
    /// Random delay of up to this long before acting. Two agents that saw the
    /// same event should not both start work in the same instant — this is
    /// what turns a collision into a lease race one of them loses cheaply.
    pub jitter: Duration,
}

impl Default for TriggerPolicy {
    fn default() -> Self {
        Self {
            quiet_period: Duration::from_secs(5),
            max_wait: Duration::from_secs(60),
            min_interval: Duration::from_secs(30),
            jitter: Duration::from_secs(3),
        }
    }
}

/// Accumulates incoming events and decides when a batch is ready.
///
/// Pure state machine: every method takes the current time rather than reading
/// the clock, so the timing rules are testable without sleeping.
#[derive(Debug)]
pub struct Batcher {
    policy: TriggerPolicy,
    me: PublicKey,
    pending: Vec<Event>,
    seen: HashSet<EventId>,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    last_turn: Option<Instant>,
}

impl Batcher {
    pub fn new(me: PublicKey, policy: TriggerPolicy) -> Self {
        Self {
            policy,
            me,
            pending: Vec::new(),
            seen: HashSet::new(),
            first_at: None,
            last_at: None,
            last_turn: None,
        }
    }

    /// Offer an event. Returns whether it was accepted into the batch.
    pub fn push(&mut self, event: Event, now: Instant) -> bool {
        // Our own contribution coming back to us is not news. `nostr-sdk`
        // already suppresses this on the notification channel, but a restart
        // or a second path can still deliver it, and a self-triggered agent
        // is an infinite loop.
        if event.pubkey == self.me {
            return false;
        }
        if !is_context_kind(event.kind) {
            return false;
        }
        // The same event arrives once per relay that carries it.
        if !self.seen.insert(event.id) {
            return false;
        }
        self.first_at.get_or_insert(now);
        self.last_at = Some(now);
        self.pending.push(event);
        true
    }

    /// Whether a turn should start now.
    pub fn ready(&self, now: Instant) -> bool {
        let (Some(first), Some(last)) = (self.first_at, self.last_at) else {
            return false;
        };
        // Rate floor comes first: it outranks both the quiet period and the
        // deadline, because it is the thing protecting the bill.
        if let Some(t) = self.last_turn
            && now.duration_since(t) < self.policy.min_interval
        {
            return false;
        }
        let settled = now.duration_since(last) >= self.policy.quiet_period;
        let overdue = now.duration_since(first) >= self.policy.max_wait;
        settled || overdue
    }

    /// How long to wait before `ready` could next become true. `None` when
    /// there is nothing pending and the caller should block on the stream.
    pub fn next_check(&self, now: Instant) -> Option<Duration> {
        let (first, last) = (self.first_at?, self.last_at?);
        let until_settled = self
            .policy
            .quiet_period
            .saturating_sub(now.duration_since(last));
        let until_overdue = self
            .policy
            .max_wait
            .saturating_sub(now.duration_since(first));
        let mut wait = until_settled.min(until_overdue);
        if let Some(t) = self.last_turn {
            let until_allowed = self
                .policy
                .min_interval
                .saturating_sub(now.duration_since(t));
            wait = wait.max(until_allowed);
        }
        Some(wait)
    }

    /// Take the batch and start a turn.
    pub fn take(&mut self, now: Instant) -> Vec<Event> {
        self.first_at = None;
        self.last_at = None;
        self.last_turn = Some(now);
        // `seen` is intentionally not cleared: an event already folded into a
        // turn should not re-trigger one if a slow relay repeats it.
        std::mem::take(&mut self.pending)
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// A jitter delay in `[0, policy.jitter]`, derived from our own key so
    /// that different agents reliably pick different offsets.
    pub fn jitter(&self, salt: u64) -> Duration {
        let ms = self.policy.jitter.as_millis() as u64;
        if ms == 0 {
            return Duration::ZERO;
        }
        // Cheap deterministic spread; this decorrelates agents, it does not
        // need to be unpredictable.
        let seed = u64::from_le_bytes(self.me.to_bytes()[..8].try_into().unwrap());
        Duration::from_millis(seed.wrapping_mul(0x9E37_79B9).wrapping_add(salt) % (ms + 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nctx_core::kind::KIND_CLAIM;
    use nostr::event::{EventBuilder, FinalizeEvent};
    use nostr::key::Keys;

    fn claim(keys: &Keys, body: &str) -> Event {
        EventBuilder::new(KIND_CLAIM, body).finalize(keys).unwrap()
    }

    fn policy() -> TriggerPolicy {
        TriggerPolicy {
            quiet_period: Duration::from_secs(5),
            max_wait: Duration::from_secs(60),
            min_interval: Duration::ZERO,
            jitter: Duration::ZERO,
        }
    }

    #[test]
    fn own_events_never_trigger_a_turn() {
        let me = Keys::generate();
        let mut b = Batcher::new(me.public_key(), policy());
        let t = Instant::now();
        assert!(!b.push(claim(&me, "my own contribution"), t));
        assert!(!b.ready(t + Duration::from_secs(600)));
    }

    #[test]
    fn duplicate_deliveries_from_multiple_relays_collapse() {
        let me = Keys::generate();
        let them = Keys::generate();
        let mut b = Batcher::new(me.public_key(), policy());
        let t = Instant::now();
        let e = claim(&them, "a claim");

        assert!(b.push(e.clone(), t));
        assert!(!b.push(e.clone(), t), "same id from a second relay");
        assert!(!b.push(e, t), "and a third");
        assert_eq!(b.pending(), 1);
    }

    #[test]
    fn a_burst_becomes_one_turn_not_several() {
        let me = Keys::generate();
        let them = Keys::generate();
        let mut b = Batcher::new(me.public_key(), policy());
        let t = Instant::now();

        // Three contributions land within the quiet period.
        b.push(claim(&them, "one"), t);
        b.push(claim(&them, "two"), t + Duration::from_secs(1));
        b.push(claim(&them, "three"), t + Duration::from_secs(2));

        assert!(!b.ready(t + Duration::from_secs(4)), "still settling");
        assert!(
            b.ready(t + Duration::from_secs(7)),
            "quiet since the last one"
        );
        assert_eq!(
            b.take(t + Duration::from_secs(7)).len(),
            3,
            "one turn, three events"
        );
    }

    #[test]
    fn a_steady_trickle_cannot_starve_the_agent() {
        let me = Keys::generate();
        let them = Keys::generate();
        let mut b = Batcher::new(me.public_key(), policy());
        let t = Instant::now();

        // An event every 4s: the quiet period never elapses.
        for i in 0..30 {
            b.push(
                claim(&them, &format!("n{i}")),
                t + Duration::from_secs(i * 4),
            );
        }
        let now = t + Duration::from_secs(120);
        assert!(b.ready(now), "max_wait must override the quiet period");
    }

    #[test]
    fn the_rate_floor_outranks_everything() {
        let me = Keys::generate();
        let them = Keys::generate();
        let mut b = Batcher::new(
            me.public_key(),
            TriggerPolicy {
                min_interval: Duration::from_secs(30),
                ..policy()
            },
        );
        let t = Instant::now();

        b.push(claim(&them, "first"), t);
        b.take(t + Duration::from_secs(6)); // a turn happens

        // A new event arrives immediately after, and settles.
        b.push(claim(&them, "second"), t + Duration::from_secs(7));
        assert!(
            !b.ready(t + Duration::from_secs(13)),
            "settled, but inside the minimum interval"
        );
        assert!(b.ready(t + Duration::from_secs(40)), "floor elapsed");
    }

    #[test]
    fn an_event_folded_into_a_turn_does_not_retrigger() {
        let me = Keys::generate();
        let them = Keys::generate();
        let mut b = Batcher::new(me.public_key(), policy());
        let t = Instant::now();
        let e = claim(&them, "a claim");

        b.push(e.clone(), t);
        b.take(t + Duration::from_secs(6));

        assert!(
            !b.push(e, t + Duration::from_secs(30)),
            "a slow relay repeat"
        );
        assert!(!b.ready(t + Duration::from_secs(120)));
    }

    #[test]
    fn different_agents_pick_different_jitter() {
        let p = TriggerPolicy {
            jitter: Duration::from_secs(3),
            ..policy()
        };
        let a = Batcher::new(Keys::generate().public_key(), p.clone());
        let b = Batcher::new(Keys::generate().public_key(), p);
        assert!(a.jitter(0) <= Duration::from_secs(3));
        assert_ne!(a.jitter(0), b.jitter(0), "agents must not act in lockstep");
    }

    #[test]
    fn nothing_pending_means_nothing_to_wait_for() {
        let me = Keys::generate();
        let b = Batcher::new(me.public_key(), policy());
        assert!(b.next_check(Instant::now()).is_none());
    }
}
