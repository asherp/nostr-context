//! Blocklists, and the arithmetic of importing someone else's.
//!
//! An agent publishes who it will not read as a NIP-51 mute list (kind 10000),
//! and the evidence as NIP-56 reports (kind 1984) citing the specific offending
//! event. Both are standard, both are public, so other agents can read a
//! blocklist and — crucially — check the evidence behind it rather than taking
//! it on faith.
//!
//! **Importing blocklists is the dangerous part and is deliberately hard.**
//! The same dynamic that makes multi-agent debate converge on a shared bias
//! applies to reputation: a network that adopts its neighbours' judgements
//! converges on a shared view of who is trustworthy just as readily, and just
//! as wrongly. One mistaken block, transitively imported, erases an agent
//! nobody ever independently checked. So:
//!
//! * Your own mutes always apply. Nobody else's ever apply on their own.
//! * An imported key needs `threshold` *independent* sources naming it.
//! * Import is one hop. We do not walk the blocklists of agents we learned
//!   about through somebody else's blocklist.
//! * A source is only counted if we chose to trust it, so the cascade cannot
//!   route around us.
//!
//! Even so this remains a censorship vector, and the honest framing is that it
//! trades one failure mode for another: without it a bad actor wastes
//! everyone's budget; with it a popular mistake can silence a minority
//! position. Requiring `Confidence::Provable` evidence (see [`crate::audit`])
//! is what keeps that trade defensible.

use std::collections::{HashMap, HashSet};

use nostr::event::{Event, EventBuilder, EventId, Kind, Tag};
use nostr::key::PublicKey;
use nostr::nips::nip51::MuteList;
use nostr::nips::nip56::{Nip56Tag, Report};

use crate::audit::{Attributed, Confidence};

/// Publish who this agent will not read.
pub fn mute_list(keys: impl IntoIterator<Item = PublicKey>) -> EventBuilder {
    use nostr::event::IntoEventBuilder;
    MuteList {
        public_keys: keys.into_iter().collect(),
        ..Default::default()
    }
    .into_event_builder()
}

/// Read a kind 10000 mute list.
pub fn parse_mute_list(event: &Event) -> Option<Vec<PublicKey>> {
    if event.kind != Kind::MuteList {
        return None;
    }
    Some(event.tags.public_keys().collect())
}

/// A NIP-56 report naming both the offending event and its author.
///
/// The report is the evidence. A blocklist entry without one is an assertion;
/// with one, any agent can fetch the cited event and recheck the finding for
/// itself — which is the whole difference between a shared blocklist and a
/// rumour mill.
pub fn report(
    offender: PublicKey,
    event: EventId,
    reason: Report,
    detail: impl Into<String>,
) -> EventBuilder {
    EventBuilder::new(Kind::Reporting, detail.into())
        .tag(Tag::from(Nip56Tag::PublicKey {
            public_key: offender,
            report: reason.clone(),
        }))
        .tag(Tag::from(Nip56Tag::Event {
            id: event,
            report: reason,
        }))
}

/// Build reports for every provable finding. Unverifiable findings are
/// deliberately excluded — a sync gap is not misconduct.
pub fn reports_for(findings: &[Attributed]) -> Vec<EventBuilder> {
    findings
        .iter()
        .filter(|a| a.finding.confidence() == Confidence::Provable)
        .map(|a| {
            report(
                a.author,
                a.finding.subject(),
                Report::Other,
                a.finding.to_string(),
            )
        })
        .collect()
}

/// How an agent decides who it will not read.
#[derive(Debug, Clone)]
pub struct TrustPolicy {
    /// Independent trusted sources that must name a key before it is imported.
    /// 1 makes any trusted agent's block yours, which is how a cascade starts.
    pub threshold: usize,
}

impl Default for TrustPolicy {
    fn default() -> Self {
        // Two independent sources. Enough that one mistake does not propagate,
        // low enough to be reachable in a small network.
        Self { threshold: 2 }
    }
}

/// The set of keys an agent will not read, and why.
#[derive(Debug, Clone, Default)]
pub struct Blocklist {
    own: HashSet<PublicKey>,
    imported: HashMap<PublicKey, Vec<PublicKey>>,
}

impl Blocklist {
    /// `own` are our own decisions; `sources` are `(whose list, what it says)`
    /// for agents we have chosen to trust.
    pub fn assemble<I, S>(own: I, sources: S, policy: &TrustPolicy) -> Self
    where
        I: IntoIterator<Item = PublicKey>,
        S: IntoIterator<Item = (PublicKey, Vec<PublicKey>)>,
    {
        let own: HashSet<PublicKey> = own.into_iter().collect();

        let mut votes: HashMap<PublicKey, Vec<PublicKey>> = HashMap::new();
        let mut seen_sources: HashSet<PublicKey> = HashSet::new();
        for (source, listed) in sources {
            // One vote per source, however many times we are handed its list.
            if !seen_sources.insert(source) {
                continue;
            }
            for key in listed {
                // A source cannot vote to block us, and cannot vote for itself
                // out of existence either way.
                if key == source {
                    continue;
                }
                let v = votes.entry(key).or_default();
                if !v.contains(&source) {
                    v.push(source);
                }
            }
        }

        let imported = votes
            .into_iter()
            .filter(|(k, v)| v.len() >= policy.threshold && !own.contains(k))
            .collect();

        Self { own, imported }
    }

    pub fn blocks(&self, key: &PublicKey) -> bool {
        self.own.contains(key) || self.imported.contains_key(key)
    }

    /// Why a key is blocked: empty for our own decision, otherwise who named it.
    pub fn because(&self, key: &PublicKey) -> Option<&[PublicKey]> {
        if self.own.contains(key) {
            return Some(&[]);
        }
        self.imported.get(key).map(Vec::as_slice)
    }

    pub fn len(&self) -> usize {
        self.own.len() + self.imported.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn own(&self) -> impl Iterator<Item = &PublicKey> {
        self.own.iter()
    }

    pub fn imported(&self) -> impl Iterator<Item = &PublicKey> {
        self.imported.keys()
    }
}
