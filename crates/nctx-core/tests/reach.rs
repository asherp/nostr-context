//! Reach: an agent's context window as its depth into the graph, and what a
//! summary does for agents that cannot afford the primaries.

use nctx_core::*;
use nostr::event::{Event, EventBuilder, EventId, FinalizeEvent};
use nostr::key::Keys;
use nostr::nips::nip01::Metadata;
use nostr::types::Timestamp;

fn sign(keys: &Keys, b: EventBuilder, ts: u64) -> Event {
    b.custom_created_at(Timestamp::from_secs(ts))
        .finalize(keys)
        .unwrap()
}

/// A single chain of `len` claims hanging off a task, each citing the last —
/// a refinement loop as it looks once written down.
fn chain(len: usize) -> (Vec<Event>, EventId, Keys) {
    let k = Keys::generate();
    let task = sign(&k, Task::new("the problem").build(), 1_000);
    let root = task.id;
    let mut events = vec![task];
    let mut parent = root;
    for i in 0..len {
        let e = sign(
            &k,
            Claim::new(
                format!("step {i}: a moderately wordy contribution to the argument"),
                root,
            )
            .parent(parent)
            .build(),
            1_100 + i as u64,
        );
        parent = e.id;
        events.push(e);
    }
    (events, root, k)
}

#[test]
fn a_bigger_context_window_reaches_deeper() {
    let (events, _root, _k) = chain(12);
    let dag = ContextDag::from_events(&events);
    let est = CharRatio::default();

    let small = reach(&dag, Budget::new(120, 0), &est);
    let large = reach(&dag, Budget::new(4_000, 0), &est);

    assert!(
        small.exhausted,
        "a small window cannot hold the whole chain"
    );
    assert!(
        large.depth > small.depth,
        "a larger window must reach further back: {} vs {}",
        large.depth,
        small.depth
    );
    assert!(!large.exhausted, "a large window holds the whole history");
}

#[test]
fn an_agent_that_cannot_hold_the_chain_should_not_extend_it() {
    let (events, _root, _k) = chain(12);
    let dag = ContextDag::from_events(&events);
    let est = CharRatio::default();

    let small = reach(&dag, Budget::new(120, 0), &est);
    assert!(
        !small.can_engage(small.depth + 5),
        "adding to an argument you cannot read is how a chain drifts"
    );
    assert!(
        small.can_engage(small.depth),
        "what it can hold, it may answer"
    );

    // An agent that can hold everything is never depth-limited.
    let large = reach(&dag, Budget::new(4_000, 0), &est);
    assert!(large.can_engage(9_999));
}

#[test]
fn a_summary_lets_a_small_model_cover_what_it_could_not_read() {
    let (mut events, root, k) = chain(12);

    // Budget that reaches only a little way back through primaries.
    let est = CharRatio::default();
    let budget = Budget::new(200, 0);
    let before = reach(&ContextDag::from_events(&events), budget, &est);

    // A larger agent compresses the older half of the chain.
    let older: Vec<EventId> = events[1..7].iter().map(|e| e.id).collect();
    let n_summarised = older.len();
    events.push(sign(
        &k,
        Summary::new("steps 0-5 established the base case.", root, older).build(),
        1_200,
    ));

    let after = reach(&ContextDag::from_events(&events), budget, &est);

    assert!(
        after.shortcuts > 0,
        "the walk should cross the summarised region via the summary"
    );
    assert!(
        after.covered > before.covered,
        "the same budget must now account for more of the record: {} -> {}",
        before.covered,
        after.covered
    );
    assert!(
        after.leverage() > 1.0,
        "leverage is what the summary bought: {}",
        after.leverage()
    );
    assert!(
        after.covered >= n_summarised,
        "a single summary node stands in for everything it lists"
    );
}

#[test]
fn reach_is_zero_on_an_empty_graph() {
    let dag = ContextDag::new();
    let r = reach(&dag, Budget::default(), &CharRatio::default());
    assert_eq!(r.depth, 0);
    assert_eq!(r.nodes, 0);
    assert!(!r.exhausted);
}

// ---------------------------------------------------------------------------
// Profile
// ---------------------------------------------------------------------------

#[test]
fn profile_round_trips_through_a_kind_0_event() {
    let k = Keys::generate();
    let p = AgentProfile::new()
        .name("prover-opus")
        .about("proves things")
        .model("claude-opus-5")
        .provider("anthropic")
        .context_window(1_000_000)
        .temperature(0.7)
        .role("prover");

    let event = p.build().finalize(&k).unwrap();
    assert_eq!(
        event.kind,
        nostr::event::Kind::Metadata,
        "must be a normal profile"
    );

    let back = AgentProfile::from_event(&event).unwrap();
    assert_eq!(back, p);
}

#[test]
fn an_ordinary_human_profile_parses_without_our_fields() {
    let k = Keys::generate();
    // What a general-purpose client would publish.
    let m = Metadata::new().name("alice").about("a person");
    let event = EventBuilder::new(nostr::event::Kind::Metadata, m.as_json())
        .finalize(&k)
        .unwrap();

    let p = AgentProfile::from_event(&event).unwrap();
    assert_eq!(p.name.as_deref(), Some("alice"));
    assert_eq!(p.model, None, "absence of our fields is not an error");
    assert_eq!(p.context_window, None);
}

#[test]
fn heterogeneity_is_only_claimed_when_it_is_visible() {
    let opus = AgentProfile::new().model("claude-opus-5").temperature(0.7);
    let other = AgentProfile::new()
        .model("some-other-model")
        .temperature(0.7);
    let same = AgentProfile::new().model("claude-opus-5").temperature(0.7);
    let hotter = AgentProfile::new().model("claude-opus-5").temperature(1.0);
    let unknown = AgentProfile::new();

    assert!(opus.differs_from(&other), "different models");
    assert!(
        !opus.differs_from(&same),
        "identical agents are not diverse"
    );
    assert!(opus.differs_from(&hotter), "temperature spread counts");

    // The conservative case: assuming diversity we cannot see is exactly the
    // mistake that makes homogeneous debate look productive.
    assert!(
        !unknown.differs_from(&unknown),
        "two agents that never said what they are are not known to differ"
    );
    assert!(!opus.differs_from(&unknown));
}
