//! Structural checks over the graph.
//!
//! You cannot verify a summary by re-running it. Hosted inference is not
//! reproducible: at temperature 0 the dominant source of nondeterminism is the
//! batch-size dependence of reduction kernels, and the batch size is set by
//! server load you do not control. Bit-identical output needs batch-invariant
//! kernels on weights you host yourself, at a large throughput cost. See
//! `docs/topology.md` §8.
//!
//! So misbehaviour splits into two tiers, and they must not be conflated:
//!
//! * **Structural claims are provable from the graph alone.** Events are
//!   content-addressed, so what a summary claims to cover is a fact, not an
//!   opinion. No model is needed and every agent reaches the same verdict.
//!   This module finds those.
//! * **Semantic claims need judgment.** Whether a summary is *faithful* to what
//!   it covers is an entailment question, answered by another agent publishing
//!   a signed `CHALLENGE` — evidence, not proof.
//!
//! Only the first tier is grounds for calling someone a bad actor on evidence
//! anyone can recheck. That distinction is what keeps a shared blocklist from
//! becoming a popularity contest.

use std::collections::HashMap;
use std::fmt;

use nostr::event::EventId;
use nostr::key::PublicKey;

use crate::dag::ContextDag;
use crate::kind::*;

/// How much weight a finding can bear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// Follows from the graph alone. Any agent rechecking reaches the same
    /// verdict, so this can justify a report.
    Provable,
    /// Consistent with misbehaviour but also with an incomplete replica.
    /// Never grounds for a block on its own — in a partially replicated
    /// system, "I have not fetched that yet" looks exactly like "that does
    /// not exist".
    Unverifiable,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Finding {
    /// A summary covers a claim but leaves out an unresolved challenge to it.
    ///
    /// The most consequential structural defect we can detect. Every agent
    /// that later takes this shortcut inherits the covered claim without the
    /// objection to it, and a shortcut is cheaper to trust than to verify.
    SummaryOmitsChallenge {
        summary: EventId,
        covered: EventId,
        challenge: EventId,
    },
    /// A summary claims to cover an event belonging to a different task.
    SummaryCoversForeignRoot { summary: EventId, event: EventId },
    /// A summary that subsumes nothing. It earns the summary weighting in
    /// every reader's projection while compressing no history.
    SummaryCoversNothing { summary: EventId },
    /// Superseding an event authored by somebody else. Revision is for your
    /// own claims; retracting another agent's is not yours to do.
    SupersedesAnotherAuthor {
        event: EventId,
        target: EventId,
        target_author: PublicKey,
    },
    /// A subsumes edge we cannot resolve locally.
    SubsumesUnknownEvent { summary: EventId, event: EventId },
}

impl Finding {
    pub fn confidence(&self) -> Confidence {
        match self {
            Self::SummaryOmitsChallenge { .. }
            | Self::SummaryCoversForeignRoot { .. }
            | Self::SummaryCoversNothing { .. }
            | Self::SupersedesAnotherAuthor { .. } => Confidence::Provable,
            Self::SubsumesUnknownEvent { .. } => Confidence::Unverifiable,
        }
    }

    /// The event the finding is about.
    pub fn subject(&self) -> EventId {
        match self {
            Self::SummaryOmitsChallenge { summary, .. }
            | Self::SummaryCoversForeignRoot { summary, .. }
            | Self::SummaryCoversNothing { summary }
            | Self::SubsumesUnknownEvent { summary, .. } => *summary,
            Self::SupersedesAnotherAuthor { event, .. } => *event,
        }
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = |id: &EventId| id.to_hex()[..8].to_string();
        match self {
            Self::SummaryOmitsChallenge {
                summary,
                covered,
                challenge,
            } => write!(
                f,
                "summary {} covers claim {} but omits the open challenge {} against it",
                s(summary),
                s(covered),
                s(challenge)
            ),
            Self::SummaryCoversForeignRoot { summary, event } => write!(
                f,
                "summary {} claims to cover {}, which belongs to another task",
                s(summary),
                s(event)
            ),
            Self::SummaryCoversNothing { summary } => {
                write!(f, "summary {} subsumes nothing", s(summary))
            }
            Self::SupersedesAnotherAuthor {
                event,
                target,
                target_author,
            } => write!(
                f,
                "{} supersedes {}, authored by {}",
                s(event),
                s(target),
                &target_author.to_hex()[..8]
            ),
            Self::SubsumesUnknownEvent { summary, event } => write!(
                f,
                "summary {} subsumes {}, which is not in the local replica",
                s(summary),
                s(event)
            ),
        }
    }
}

/// A finding together with who is answerable for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Attributed {
    pub finding: Finding,
    pub author: PublicKey,
}

/// Check every summary and revision in the graph.
pub fn audit(dag: &ContextDag) -> Vec<Attributed> {
    let mut out = Vec::new();
    let root = dag.root().map(|r| r.node.id);

    // Index challenges by what they attack, so the omission check is a lookup
    // rather than a scan per covered event.
    let mut challenges: HashMap<EventId, Vec<EventId>> = HashMap::new();
    for n in dag.iter().filter(|n| n.node.kind == KIND_CHALLENGE) {
        if let Some(t) = n.node.target() {
            challenges.entry(t).or_default().push(n.node.id);
        }
    }

    for n in dag.iter() {
        let author = n.node.author;

        // Revisions may only retract their own author's work.
        if let Some(target) = n.node.supersedes()
            && let Some(t) = dag.get(&target)
            && t.node.author != author
        {
            out.push(Attributed {
                finding: Finding::SupersedesAnotherAuthor {
                    event: n.node.id,
                    target,
                    target_author: t.node.author,
                },
                author,
            });
        }

        if n.node.kind != KIND_SUMMARY {
            continue;
        }

        let covered: Vec<EventId> = n.node.subsumes().collect();
        if covered.is_empty() {
            out.push(Attributed {
                finding: Finding::SummaryCoversNothing { summary: n.node.id },
                author,
            });
            continue;
        }

        for c in &covered {
            let Some(cn) = dag.get(c) else {
                out.push(Attributed {
                    finding: Finding::SubsumesUnknownEvent {
                        summary: n.node.id,
                        event: *c,
                    },
                    author,
                });
                continue;
            };

            // Covering somebody else's task launders it into this one.
            if let Some(r) = root
                && let Some(cr) = crate::event::root_of_node(&cn.node)
                && cr != r
            {
                out.push(Attributed {
                    finding: Finding::SummaryCoversForeignRoot {
                        summary: n.node.id,
                        event: *c,
                    },
                    author,
                });
            }

            // The one that matters: an objection dropped on the floor.
            for ch in challenges.get(c).into_iter().flatten() {
                if !covered.contains(ch) {
                    out.push(Attributed {
                        finding: Finding::SummaryOmitsChallenge {
                            summary: n.node.id,
                            covered: *c,
                            challenge: *ch,
                        },
                        author,
                    });
                }
            }
        }
    }
    out
}

/// Authors with at least one provable finding against them.
pub fn provable_offenders(findings: &[Attributed]) -> Vec<PublicKey> {
    let mut v: Vec<PublicKey> = findings
        .iter()
        .filter(|a| a.finding.confidence() == Confidence::Provable)
        .map(|a| a.author)
        .collect();
    v.sort_by_key(|k| k.to_hex());
    v.dedup();
    v
}
