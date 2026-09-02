//! Structural audit and shared blocklists.

use nctx_core::audit::{Confidence, Finding, provable_offenders};
use nctx_core::*;
use nostr::event::{Event, EventBuilder, FinalizeEvent};
use nostr::key::{Keys, PublicKey};
use nostr::types::Timestamp;

fn sign(k: &Keys, b: EventBuilder, ts: u64) -> Event {
    b.custom_created_at(Timestamp::from_secs(ts))
        .finalize(k)
        .unwrap()
}

#[test]
fn a_summary_that_buries_an_objection_is_caught_without_any_model() {
    let alice = Keys::generate();
    let bob = Keys::generate();

    let task = sign(&alice, Task::new("the problem").build(), 1_000);
    let root = task.id;
    let claim = sign(
        &alice,
        Claim::new("n is prime for all n", root)
            .parent(root)
            .build(),
        1_100,
    );
    let challenge = sign(
        &bob,
        Challenge::new("n = 4 is a counterexample", root, claim.id).build(),
        1_200,
    );

    // Alice compresses her own claim and quietly leaves out Bob's refutation.
    let bad = sign(
        &alice,
        Summary::new("established: n is prime for all n", root, vec![claim.id]).build(),
        1_300,
    );

    let dag =
        ContextDag::from_events(&[task.clone(), claim.clone(), challenge.clone(), bad.clone()]);
    let findings = audit(&dag);

    let omission = findings
        .iter()
        .find(|a| matches!(a.finding, Finding::SummaryOmitsChallenge { .. }))
        .expect("burying an open challenge must be detected");
    assert_eq!(
        omission.author,
        alice.public_key(),
        "attributed to the summariser"
    );
    assert_eq!(omission.finding.confidence(), Confidence::Provable);

    // Including the challenge clears it: the summary now carries the objection.
    let good = sign(
        &alice,
        Summary::new(
            "claimed n prime for all n; refuted at n = 4",
            root,
            vec![claim.id, challenge.id],
        )
        .build(),
        1_400,
    );
    let ok_dag = ContextDag::from_events(&[task, claim, challenge, good]);
    assert!(
        !audit(&ok_dag)
            .iter()
            .any(|a| matches!(a.finding, Finding::SummaryOmitsChallenge { .. })),
        "a summary that carries the objection is not an omission"
    );
}

#[test]
fn retracting_someone_elses_claim_is_provable_misconduct() {
    let alice = Keys::generate();
    let bob = Keys::generate();

    let task = sign(&alice, Task::new("the problem").build(), 1_000);
    let root = task.id;
    let alices = sign(
        &alice,
        Claim::new("my result", root).parent(root).build(),
        1_100,
    );

    // Bob tries to supersede Alice's claim with his own.
    let bobs = sign(
        &bob,
        Claim::new("actually, mine", root)
            .parent(root)
            .supersedes(alices.id)
            .build(),
        1_200,
    );

    let dag = ContextDag::from_events(&[task, alices, bobs]);
    let findings = audit(&dag);
    let f = findings
        .iter()
        .find(|a| matches!(a.finding, Finding::SupersedesAnotherAuthor { .. }))
        .expect("revision is for your own claims");
    assert_eq!(f.author, bob.public_key());
    assert_eq!(provable_offenders(&findings), vec![bob.public_key()]);
}

#[test]
fn an_empty_summary_earns_weighting_it_did_not_pay_for() {
    let k = Keys::generate();
    let task = sign(&k, Task::new("the problem").build(), 1_000);
    let root = task.id;
    let hollow = sign(
        &k,
        Summary::new("everything is fine", root, vec![]).build(),
        1_100,
    );

    let dag = ContextDag::from_events(&[task, hollow]);
    assert!(
        audit(&dag)
            .iter()
            .any(|a| matches!(a.finding, Finding::SummaryCoversNothing { .. }))
    );
}

#[test]
fn a_missing_event_is_a_sync_gap_not_an_accusation() {
    let k = Keys::generate();
    let other = Keys::generate();

    let task = sign(&k, Task::new("the problem").build(), 1_000);
    let root = task.id;
    let absent = sign(
        &other,
        Claim::new("not in our replica", root).parent(root).build(),
        1_050,
    );
    let summary = sign(
        &k,
        Summary::new(
            "covers something we have not fetched",
            root,
            vec![absent.id],
        )
        .build(),
        1_100,
    );

    // Note: `absent` is deliberately not in the DAG.
    let dag = ContextDag::from_events(&[task, summary]);
    let findings = audit(&dag);

    assert!(
        findings
            .iter()
            .any(|a| matches!(a.finding, Finding::SubsumesUnknownEvent { .. }))
    );
    assert!(
        provable_offenders(&findings).is_empty(),
        "in a partly replicated system, not-fetched-yet looks exactly like does-not-exist"
    );
}

// ---------------------------------------------------------------------------
// Shared blocklists
// ---------------------------------------------------------------------------

fn pk() -> PublicKey {
    Keys::generate().public_key()
}

#[test]
fn one_neighbours_opinion_is_not_enough_to_block_someone() {
    let bad = pk();
    let a = pk();
    let policy = TrustPolicy::default(); // threshold 2

    let single = Blocklist::assemble([], [(a, vec![bad])], &policy);
    assert!(
        !single.blocks(&bad),
        "one mistaken block must not propagate through the network"
    );

    let b = pk();
    let two = Blocklist::assemble([], [(a, vec![bad]), (b, vec![bad])], &policy);
    assert!(two.blocks(&bad), "independent agreement carries it");
    assert_eq!(two.because(&bad).unwrap().len(), 2);
}

#[test]
fn one_source_cannot_vote_twice() {
    let bad = pk();
    let a = pk();
    // The same agent's list handed to us twice is still one opinion.
    let b = Blocklist::assemble(
        [],
        [(a, vec![bad]), (a, vec![bad])],
        &TrustPolicy::default(),
    );
    assert!(!b.blocks(&bad));
}

#[test]
fn our_own_decision_needs_nobody_elses_agreement() {
    let bad = pk();
    let b = Blocklist::assemble([bad], [], &TrustPolicy::default());
    assert!(b.blocks(&bad));
    assert_eq!(b.because(&bad).unwrap().len(), 0, "ours, not imported");
}

#[test]
fn a_mute_list_round_trips_as_a_standard_nostr_event() {
    let k = Keys::generate();
    let x = pk();
    let y = pk();

    let event = trust::mute_list([x, y]).finalize(&k).unwrap();
    assert_eq!(
        event.kind,
        nostr::event::Kind::MuteList,
        "kind 10000, not a custom kind"
    );

    let back = trust::parse_mute_list(&event).unwrap();
    assert!(back.contains(&x) && back.contains(&y));
}

#[test]
fn reports_are_raised_only_for_provable_findings() {
    let alice = Keys::generate();
    let k = Keys::generate();

    // A graph containing one provable finding and one unverifiable one.
    let task = sign(&alice, Task::new("p").build(), 1_000);
    let root = task.id;
    let hollow = sign(&alice, Summary::new("nothing", root, vec![]).build(), 1_100);
    let ghost = sign(
        &alice,
        Claim::new("absent", root).parent(root).build(),
        1_050,
    );
    let dangling = sign(
        &alice,
        Summary::new("covers a ghost", root, vec![ghost.id]).build(),
        1_200,
    );

    let dag = ContextDag::from_events(&[task, hollow, dangling]);
    let findings = audit(&dag);
    assert!(findings.len() >= 2, "both kinds present");

    let reports = trust::reports_for(&findings);
    assert_eq!(reports.len(), 1, "a sync gap is not misconduct");

    let event = reports.into_iter().next().unwrap().finalize(&k).unwrap();
    assert_eq!(event.kind, nostr::event::Kind::Reporting, "kind 1984");
    assert!(
        event.tags.public_keys().any(|p| p == alice.public_key()),
        "the report names who is answerable"
    );
    assert!(
        !event.content.is_empty(),
        "and carries the finding so anyone can recheck it"
    );
}
