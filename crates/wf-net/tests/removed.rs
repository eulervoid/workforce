//! A device that was removed is refused by every device that knows of it, and told so.

mod common;

use common::SharedReplica;

use std::collections::BTreeSet;
use std::time::Duration;

use wf_core::event::{DeviceRemoved, EventBody};
use wf_core::id::{EventId, TaskId};
use wf_core::identity::{DeviceSigner, Signed};
use wf_core::testing::*;
use wf_net::{NetError, Network, Node, Refusal, admit};
use wf_store::{RedbStore, Replica};

fn replica(fixture: &Fixture) -> SharedReplica<RedbStore> {
    let mut replica = Replica::open(RedbStore::in_memory().unwrap(), fixture.workforce()).unwrap();
    replica.receive(fixture.genesis.clone()).unwrap();
    SharedReplica::new(replica)
}

/// A replica of device 0 that removed device 1, and what the principal signed for it.
fn after_the_removal(fixture: &Fixture) -> (SharedReplica<RedbStore>, Signed<DeviceRemoved>) {
    let replica = replica(fixture);
    let body = fixture.remove_device(0, fixture.devices[1].key());
    let EventBody::DeviceRemoved(signed) = body.clone() else {
        unreachable!("a removal is a `DeviceRemoved`")
    };
    replica
        .lock()
        .author(&fixture.devices[0], fixture.founder_actor(), 2_000, body)
        .unwrap();
    (replica, signed)
}

async fn node(
    fixture: &Fixture,
    signer: &DeviceSigner,
    replica: &SharedReplica<RedbStore>,
) -> Node<SharedReplica<RedbStore>> {
    let node = Node::start(signer, Network::Direct).await.unwrap();
    node.serve(fixture.workforce(), replica.clone());
    node
}

/// What every protocol but joining asks before it answers.
#[tokio::test]
async fn only_devices_of_members_that_were_not_removed_are_admitted() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let unaware = replica(&fixture);
    assert_eq!(admit(&unaware, lost.key()).await.unwrap(), Ok(()));
    let (aware, signed) = after_the_removal(&fixture);
    assert_eq!(admit(&aware, keeper.key()).await.unwrap(), Ok(()));
    assert_eq!(
        admit(&aware, lost.key()).await.unwrap(),
        Err(Refusal::Removed(signed))
    );
    let stranger = DeviceSigner::from_bytes(&[200; 32]).unwrap();
    assert_eq!(
        admit(&aware, stranger.key()).await.unwrap(),
        Err(Refusal::NotAMember)
    );
}

#[tokio::test]
async fn sync_git_and_queries_refuse_a_removed_device_and_show_it_the_removal() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let fixture = Fixture::new(2);
    let workforce = fixture.workforce();
    let (served, signed) = after_the_removal(&fixture);
    let there = replica(&fixture);
    let keeper = node(&fixture, &fixture.devices[0], &served).await;
    let lost = node(&fixture, &fixture.devices[1], &there).await;
    there
        .lock()
        .author(
            &fixture.devices[1],
            fixture.founder_actor(),
            2_001,
            create("late"),
        )
        .unwrap();

    let refused = |error: NetError| {
        let NetError::Removed { removal, .. } = error else {
            panic!("not told of the removal: {error:?}");
        };
        assert_eq!(*removal, signed);
    };
    refused(
        lost.sync_with(workforce, keeper.local_addr())
            .await
            .unwrap_err(),
    );
    let (local, git) = tokio::io::duplex(1024);
    drop(git);
    refused(
        lost.git_connect(keeper.local_addr(), workforce, local)
            .await
            .unwrap_err(),
    );
    let item = TaskId::from(EventId::of(b"item"));
    refused(
        lost.query_diff(keeper.local_addr(), workforce, item, None)
            .await
            .unwrap_err(),
    );
    assert_eq!(served.lock().state().event_count(), 2, "nothing arrived");
    assert_eq!(there.lock().state().event_count(), 2, "nothing was given");

    keeper.shutdown().await;
    lost.shutdown().await;
}

#[tokio::test]
async fn the_announcements_of_a_removed_device_are_not_heard() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let fixture = Fixture::new(2);
    let workforce = fixture.workforce();
    let served = replica(&fixture);
    let keeper = node(&fixture, &fixture.devices[0], &served).await;
    let lost = node(&fixture, &fixture.devices[1], &replica(&fixture)).await;
    keeper.remember(lost.local_addr());
    lost.remember(keeper.local_addr());
    let mut heard = (keeper.heads_topic(&workforce, &[lost.device()]).await).unwrap();
    let topic = (lost.heads_topic(&workforce, &[keeper.device()]).await).unwrap();
    let heads = BTreeSet::from([EventId::of(b"head")]);
    // They are neighbors by the time the device is removed: that connection stays open.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            topic.announce(&heads).await.unwrap();
            let next = heard.heard.recv();
            if let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(500), next).await {
                return;
            }
        }
    })
    .await
    .expect("an announcement arrives before the removal");

    let removal = fixture.remove_device(0, lost.device());
    served
        .lock()
        .author(&fixture.devices[0], fixture.founder_actor(), 2_000, removal)
        .unwrap();
    // Those from before the removal that are still on their way.
    while let Ok(Some(_)) =
        tokio::time::timeout(Duration::from_millis(400), heard.heard.recv()).await
    {}
    for _ in 0..4 {
        topic.announce(&heads).await.unwrap();
        let next = tokio::time::timeout(Duration::from_millis(400), heard.heard.recv()).await;
        assert!(next.is_err(), "a removed device is not heard");
    }
    keeper.shutdown().await;
    lost.shutdown().await;
}
