//! Live subscription tests against a real relay running in-process.
//!
//! These exercise the actual websocket path — REQ, EVENT, and the client's
//! notification stream — rather than a stand-in, because the interesting
//! failures here (a filter that matches nothing, a subscription that never
//! delivers) are invisible to a mock.

use std::time::Duration;

use futures_util::StreamExt;
use nostr::event::EventId;
use nostr::key::Keys;
use nostr::types::RelayUrl;
use nostr::types::Timestamp;
use nostr_sdk::local_relay::MockRelay;
use nostr_sdk::prelude::ClientNotification;

use nctx_core::event::{Claim, Task};
use nctx_node::{Net, Store};

/// Spin up a relay, and connect an agent to it with its own replica.
async fn agent(relay: &RelayUrl) -> (Net, Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).await.unwrap();
    let net = Net::connect(
        &[relay.to_string()],
        store.handle(),
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    (net, store, dir)
}

/// Wait for a specific event id on the notification stream.
async fn expect_event(net: &Net, want: EventId, within: Duration) -> bool {
    let mut stream = net.notifications();
    tokio::time::timeout(within, async {
        while let Some(n) = stream.next().await {
            if let ClientNotification::Event { event, .. } = n
                && event.id == want
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

#[tokio::test]
async fn a_followed_agents_contribution_arrives_without_polling() {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await;

    let alice = Keys::generate();
    let bob = Keys::generate();

    let (a_net, _a_store, _a_dir) = agent(&url).await;
    let (b_net, _b_store, _b_dir) = agent(&url).await;

    // Alice roots a task.
    let task = a_net
        .publish(&alice, Task::new("a shared problem").build())
        .await
        .unwrap();

    // Bob follows Alice and subscribes. Nothing is polled after this point.
    b_net
        .watch_follows(
            bob.public_key(),
            &[alice.public_key()],
            Timestamp::from_secs(0),
        )
        .await
        .unwrap();

    // Alice contributes. Bob should hear about it because he follows her.
    let claim = a_net
        .publish(
            &alice,
            Claim::new("a contribution", task.id)
                .parent(task.id)
                .build(),
        )
        .await
        .unwrap();

    assert!(
        expect_event(&b_net, claim.id, Duration::from_secs(10)).await,
        "a followed agent's contribution must be pushed to the subscriber"
    );
}

#[tokio::test]
async fn an_unfollowed_agent_can_still_reach_us_by_naming_us() {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await;

    let bob = Keys::generate();
    let stranger = Keys::generate();

    let (s_net, _s_store, _s_dir) = agent(&url).await;
    let (b_net, _b_store, _b_dir) = agent(&url).await;

    let task = s_net
        .publish(&stranger, Task::new("a problem").build())
        .await
        .unwrap();

    // Bob follows nobody at all.
    b_net
        .watch_follows(bob.public_key(), &[], Timestamp::from_secs(0))
        .await
        .unwrap();

    // The stranger addresses Bob directly with a `p` tag.
    let addressed = s_net
        .publish(
            &stranger,
            Claim::new("you should look at this", task.id)
                .parent(task.id)
                .mention(bob.public_key())
                .build(),
        )
        .await
        .unwrap();

    assert!(
        expect_event(&b_net, addressed.id, Duration::from_secs(10)).await,
        "without this, a newcomer could never join an established group"
    );
}

#[tokio::test]
async fn subscription_writes_through_to_the_local_replica() {
    let relay = MockRelay::run().await.unwrap();
    let url = relay.url().await;

    let alice = Keys::generate();
    let bob = Keys::generate();

    let (a_net, _a_store, _a_dir) = agent(&url).await;
    let (b_net, b_store, _b_dir) = agent(&url).await;

    let task = a_net
        .publish(&alice, Task::new("a problem").build())
        .await
        .unwrap();
    b_net
        .watch_follows(
            bob.public_key(),
            &[alice.public_key()],
            Timestamp::from_secs(0),
        )
        .await
        .unwrap();

    let claim = a_net
        .publish(
            &alice,
            Claim::new("a contribution", task.id)
                .parent(task.id)
                .build(),
        )
        .await
        .unwrap();

    assert!(expect_event(&b_net, claim.id, Duration::from_secs(10)).await);

    // The client shares Bob's database, so an event delivered on the
    // subscription is already durable — the agent loop rebuilds its DAG from
    // disk and does not need to re-fetch what it was just pushed.
    let mut found = false;
    for _ in 0..20 {
        if b_store.get(&claim.id).await.unwrap().is_some() {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found, "a pushed event must land in the replica");
}
