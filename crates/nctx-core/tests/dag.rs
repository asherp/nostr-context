//! End-to-end exercises over a small, hand-built graph.

use nctx_core::*;
use nostr::event::{Event, EventId, FinalizeEvent};
use nostr::key::Keys;
use nostr::types::Timestamp;

fn at(secs: u64) -> Timestamp {
    Timestamp::from_secs(secs)
}

/// Sign `builder` as `keys` with a fixed timestamp so tests are deterministic.
fn sign(keys: &Keys, builder: nostr::event::EventBuilder, ts: u64) -> Event {
    builder.custom_created_at(at(ts)).finalize(keys).unwrap()
}

struct Fixture {
    events: Vec<Event>,
    root: EventId,
    alice: Keys,
    bob: Keys,
}

/// A task, two independent claims, a merge claim citing both, and a
/// challenge from Bob against one of Alice's claims.
fn fixture() -> Fixture {
    let alice = Keys::generate();
    let bob = Keys::generate();

    let task = sign(
        &alice,
        Task::new("Prove or refute conjecture C.")
            .topic("math")
            .build(),
        1_000,
    );
    let root = task.id;

    let a1 = sign(
        &alice,
        Claim::new("Lemma 1 holds for n > 2.", root)
            .parent(root)
            .build(),
        1_100,
    );
    let b1 = sign(
        &bob,
        Claim::new("Lemma 2 holds by induction.", root)
            .parent(root)
            .build(),
        1_200,
    );

    // A merge: cites both independent lines. This is the DAG edge that a
    // strict reply-tree could not express.
    let merge = sign(
        &alice,
        Claim::new("Combining L1 and L2 gives C for all n > 2.", root)
            .parent(a1.id)
            .parent(b1.id)
            .build(),
        1_300,
    );

    let challenge = sign(
        &bob,
        Challenge::new("L1's step for n = 3 is unjustified.", root, a1.id).build(),
        1_400,
    );

    Fixture {
        events: vec![task, a1, b1, merge, challenge],
        root,
        alice,
        bob,
    }
}

#[test]
fn builds_a_dag_with_multiple_parents() {
    let f = fixture();
    let dag = ContextDag::from_events(&f.events);

    assert_eq!(dag.len(), 5);
    assert_eq!(dag.root().unwrap().node.id, f.root);

    let merge = dag
        .iter()
        .find(|n| n.node.content.starts_with("Combining"))
        .expect("merge node present");
    assert_eq!(
        merge.node.parents().count(),
        2,
        "the merge claim must retain both causal parents"
    );

    // Root is depth 0; the two independent claims are depth 1; merge is 2.
    assert_eq!(dag.get(&f.root).unwrap().depth, 0);
    assert_eq!(merge.depth, 2);
}

#[test]
fn challenge_is_reachable_from_the_claim_it_attacks() {
    let f = fixture();
    let dag = ContextDag::from_events(&f.events);

    let a1 = dag
        .iter()
        .find(|n| n.node.content.starts_with("Lemma 1"))
        .unwrap();
    let descendants = dag.descendants(&a1.node.id);
    assert!(
        descendants.iter().any(|n| n.node.kind == KIND_CHALLENGE),
        "walking children from a claim must surface its challenges"
    );
}

#[test]
fn dangling_edges_are_reported_not_dropped() {
    let f = fixture();
    // Drop the claim that the challenge targets; the edge must survive as a
    // known gap rather than disappearing.
    let partial: Vec<Event> = f
        .events
        .iter()
        .filter(|e| !e.content.starts_with("Lemma 1"))
        .cloned()
        .collect();

    let dag = ContextDag::from_events(&partial);
    assert!(
        !dag.dangling().is_empty(),
        "an unresolved reference is a sync target, not an error"
    );
}

#[test]
fn root_survives_an_absurdly_small_budget() {
    let f = fixture();
    let dag = ContextDag::from_events(&f.events);

    let policy = ProjectionPolicy::new(at(2_000)).budget(Budget::new(30, 0));
    let p = projection::project(&dag, &policy, &CharRatio::default());

    assert_eq!(p.included(), 1, "only the goal statement fits");
    assert_eq!(p.stable[0].id, f.root);
    assert!(!p.omitted.is_empty(), "everything dropped must be listed");

    // And the stubs must reach the reader.
    let rendered = p.render();
    assert!(rendered.volatile_tail.contains("omitted for budget"));
}

#[test]
fn everything_fits_when_the_budget_is_ample() {
    let f = fixture();
    let dag = ContextDag::from_events(&f.events);

    let policy = ProjectionPolicy::new(at(2_000));
    let p = projection::project(&dag, &policy, &CharRatio::default());

    assert_eq!(p.included(), 5);
    assert!(p.omitted.is_empty());
}

#[test]
fn a_summary_displaces_what_it_subsumes() {
    let mut f = fixture();
    let a1 = f.events[1].id;
    let b1 = f.events[2].id;

    let summary = sign(
        &f.alice,
        Summary::new("L1 and L2 both established.", f.root, vec![a1, b1]).build(),
        1_500,
    );
    f.events.push(summary);

    let dag = ContextDag::from_events(&f.events);
    let policy = ProjectionPolicy::new(at(2_000));
    let p = projection::project(&dag, &policy, &CharRatio::default());

    let ids: Vec<EventId> = p
        .stable
        .iter()
        .chain(p.volatile.iter())
        .map(|s| s.id)
        .collect();
    assert!(!ids.contains(&a1), "the summary stands in for L1");
    assert!(!ids.contains(&b1), "the summary stands in for L2");
    assert_eq!(p.subsumed, 2);
    // The summary itself, the root, the merge and the challenge remain.
    assert_eq!(p.included(), 4);
}

#[test]
fn superseded_revisions_leave_the_projection() {
    let mut f = fixture();
    let a1 = f.events[1].id;

    let fixed = sign(
        &f.alice,
        Claim::new("Lemma 1 holds for n > 3 (corrected).", f.root)
            .parent(f.root)
            .supersedes(a1)
            .build(),
        1_600,
    );
    f.events.push(fixed);

    let dag = ContextDag::from_events(&f.events);
    let policy = ProjectionPolicy::new(at(2_000));
    let p = projection::project(&dag, &policy, &CharRatio::default());

    let ids: Vec<EventId> = p
        .stable
        .iter()
        .chain(p.volatile.iter())
        .map(|s| s.id)
        .collect();
    assert!(
        !ids.contains(&a1),
        "the corrected claim replaces the original"
    );
    assert_eq!(p.superseded, 1);
}

#[test]
fn challenges_to_my_own_work_outrank_everything_else() {
    let f = fixture();
    let dag = ContextDag::from_events(&f.events);

    // Alice wrote L1; Bob's challenge is aimed at her.
    let policy = ProjectionPolicy::new(at(2_000)).viewer(f.alice.public_key());
    let p = projection::project(&dag, &policy, &CharRatio::default());

    let challenge = p
        .stable
        .iter()
        .chain(p.volatile.iter())
        .find(|s| s.kind == KIND_CHALLENGE)
        .unwrap();
    let best_other = p
        .stable
        .iter()
        .chain(p.volatile.iter())
        .filter(|s| s.kind != KIND_CHALLENGE && s.score.is_finite())
        .map(|s| s.score)
        .fold(f64::MIN, f64::max);

    assert!(
        challenge.score > best_other,
        "an unanswered objection to our own claim is the thing we must not miss"
    );

    // Bob, who wrote the challenge, has no such stake in it.
    let bob_policy = ProjectionPolicy::new(at(2_000)).viewer(f.bob.public_key());
    let bp = projection::project(&dag, &bob_policy, &CharRatio::default());
    let bob_challenge_score = bp
        .stable
        .iter()
        .chain(bp.volatile.iter())
        .find(|s| s.kind == KIND_CHALLENGE)
        .unwrap()
        .score;
    assert!(bob_challenge_score < challenge.score);
}

#[test]
fn expired_leases_are_ignored() {
    let mut f = fixture();
    let a1 = f.events[1].id;

    let lease = sign(
        &f.bob,
        Lease::new("working on the n = 3 case", f.root, a1, at(1_900)).build(),
        1_450,
    );
    f.events.push(lease);
    let dag = ContextDag::from_events(&f.events);

    assert_eq!(dag.active_leases(at(1_800)).len(), 1, "live before expiry");
    assert!(
        dag.active_leases(at(2_000)).is_empty(),
        "lapsed after expiry"
    );

    // And a lapsed lease is not worth context.
    let policy = ProjectionPolicy::new(at(2_000));
    let p = projection::project(&dag, &policy, &CharRatio::default());
    assert!(
        !p.stable
            .iter()
            .chain(p.volatile.iter())
            .any(|s| s.kind == KIND_LEASE),
        "a crashed agent's lease should not clutter anyone's window"
    );
}

#[test]
fn the_stable_prefix_is_byte_identical_across_runs() {
    let f = fixture();
    let dag = ContextDag::from_events(&f.events);

    // Same graph, two different "now"s well past the stability cutoff.
    let mut p1 = ProjectionPolicy::new(at(500_000));
    p1.stable_before = at(490_000);
    let mut p2 = ProjectionPolicy::new(at(600_000));
    p2.stable_before = at(490_000);

    let a = projection::project(&dag, &p1, &CharRatio::default()).render();
    let b = projection::project(&dag, &p2, &CharRatio::default()).render();

    assert_eq!(
        a.stable_prefix, b.stable_prefix,
        "an unstable prefix would miss the prompt cache on every call"
    );
    assert!(!a.stable_prefix.is_empty());
}

#[test]
fn recent_events_stay_out_of_the_cacheable_prefix() {
    let f = fixture();
    let dag = ContextDag::from_events(&f.events);

    let mut policy = ProjectionPolicy::new(at(1_500));
    policy.stable_before = at(1_250); // task, L1, L2 settled; merge + challenge live

    let p = projection::project(&dag, &policy, &CharRatio::default());
    assert!(p.volatile.iter().all(|s| s.created_at > at(1_250)));
    assert!(
        p.stable
            .iter()
            .all(|s| s.created_at <= at(1_250) || s.id == f.root)
    );
    assert!(!p.volatile.is_empty(), "the frontier must stay live");
}
