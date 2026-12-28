//! Answers the CLI on the unix socket, for whom each connection acts ([`crate::caller`]).

use std::sync::Arc;

use serde::Serialize;
use tokio::net::UnixStream;
use wf_core::event::Event;
use wf_core::id::{HashId, WorkforceId};
use wf_core::identity::{Actor, DeviceKey};
use wf_core::invite::{InviteCode, InviteCodeError};
use wf_core::lifecycle::{Interruption, SessionEnd};
use wf_core::session::SessionRole;
use wf_core::state::State;
use wf_net::frame::{FrameError, read_frame, write_encoded_frame, write_frame};
use wf_store::{RedbStore, Replica};

use crate::caller::Caller;
use crate::failure::Failure;
use crate::peers::{PeerSync, peers_of, sync_all};
use crate::proto::{
    Call, Credential, EVENTS_PER_PAGE, Hello, HelloReply, PROTOCOL_VERSION, Reply, Request,
    state_parts,
};
use crate::{Daemon, Loaded};

pub(crate) async fn handle(daemon: Arc<Daemon>, mut stream: UnixStream) {
    let _ = converse(&daemon, &mut stream).await;
}

async fn converse(daemon: &Arc<Daemon>, stream: &mut UnixStream) -> Result<(), FrameError> {
    let hello: Hello = read_frame(stream).await?;
    if hello.version != PROTOCOL_VERSION {
        return write_frame(
            stream,
            &HelloReply::Refused {
                version: PROTOCOL_VERSION,
            },
        )
        .await;
    }
    let credential: Credential = read_frame(stream).await?;
    let Some(caller) = credential
        .token
        .and_then(|token| daemon.callers.recognize(&token))
    else {
        return write_frame(stream, &HelloReply::Unrecognized).await;
    };
    write_frame(
        stream,
        &HelloReply::Ready {
            version: PROTOCOL_VERSION,
            pid: std::process::id(),
            device: daemon.device(),
            caller,
        },
    )
    .await?;
    loop {
        let request: Request = match read_frame(stream).await {
            Ok(request) => request,
            Err(FrameError::Closed) => return Ok(()),
            Err(error) => return Err(error),
        };
        match answer(daemon, caller, request).await {
            Answer::Reply(reply) => write_reply(stream, &reply).await?,
            Answer::State(encoded) => write_state(stream, &encoded).await?,
        }
    }
}

/// What a request is answered with.
enum Answer {
    /// The encoded [`Reply`].
    Reply(Vec<u8>),
    /// The encoded [`State`], which is sent in parts.
    State(Vec<u8>),
}

async fn write_reply(stream: &mut UnixStream, reply: &[u8]) -> Result<(), FrameError> {
    match write_encoded_frame(stream, reply).await {
        Err(FrameError::TooLarge(size)) => {
            // Nothing of the answer was written, so the connection is still in step.
            let message =
                format!("the answer is {size} bytes, more than fits in one message on the socket");
            write_frame(stream, &Reply::<()>::Err(message.into())).await
        }
        other => other,
    }
}

async fn write_state(stream: &mut UnixStream, encoded: &[u8]) -> Result<(), FrameError> {
    let parts = state_parts(encoded);
    write_frame(stream, &Reply::Ok(parts.len() as u32)).await?;
    for part in parts {
        write_encoded_frame(stream, part).await?;
    }
    Ok(())
}

/// Encodes what a call is answered with.
fn reply<T: Serialize>(value: T) -> Result<Answer, Failure> {
    wf_core::encoding::encode(&Reply::Ok(value))
        .map(Answer::Reply)
        .map_err(|error| Failure::of(&error))
}

async fn answer(daemon: &Arc<Daemon>, caller: Caller, request: Request) -> Answer {
    match request {
        Request::Workforce { workforce, call } => {
            answer_call(daemon, caller, workforce, call).await
        }
        Request::Found(founding) => {
            if let Caller::Session { .. } = caller {
                return failed(
                    &"only the principal can found a workforce, not a session"
                        .to_string()
                        .into(),
                );
            }
            match daemon.found(*founding).await {
                Ok(id) => reply(id).unwrap_or_else(|failure| failed(&failure)),
                Err(error) => failed(&Failure::of(&error)),
            }
        }
    }
}

/// The answer to `call` in `workforce`.
async fn answer_call(
    daemon: &Arc<Daemon>,
    caller: Caller,
    workforce: WorkforceId,
    call: Call,
) -> Answer {
    if let Err(failure) = permit(caller, workforce, &call) {
        return failed(&failure);
    }
    let opened = match call {
        Call::Join { ref code, .. } => match check_invite(code, workforce) {
            Ok(_) => daemon.follow(workforce).await,
            Err(failure) => return failed(&failure),
        },
        Call::Follow(_) => daemon.follow(workforce).await,
        Call::State
        | Call::Event(_)
        | Call::Events { .. }
        | Call::ItemEvents(_)
        | Call::AgentEvents(_)
        | Call::Author { .. }
        | Call::SyncNow
        | Call::Fork(_)
        | Call::StartSession { .. }
        | Call::EndSession { .. }
        | Call::StopSession { .. }
        | Call::Permissions
        | Call::AnswerPermission { .. }
        | Call::Presence
        | Call::MachineFaults
        | Call::Merges
        | Call::AdoptTarget { .. }
        | Call::TargetPushed
        | Call::RetryMerge(_)
        | Call::CacheUsage
        | Call::LiveDiff { .. }
        | Call::SnapshotDiff { .. }
        | Call::TargetCommit(_)
        | Call::AwaitedCommits
        | Call::FollowTranscript(_)
        | Call::SnapshotChanges { .. } => daemon.workforce(workforce).await,
    };
    let loaded = match opened {
        Ok(loaded) => loaded,
        Err(error) => return failed(&Failure::of(&error)),
    };
    match self::call(daemon, caller, workforce, &loaded, call).await {
        Ok(reply) => reply,
        Err(failure) => failed(&failure),
    }
}

/// The invite `code` names, if it is a valid one for `workforce`. Checked before the workforce
/// is created, so a bad join leaves nothing behind.
fn check_invite(code: &str, workforce: WorkforceId) -> Result<InviteCode, Failure> {
    let code: InviteCode = code
        .parse()
        .map_err(|error: InviteCodeError| Failure::of(&error))?;
    if code.workforce != workforce {
        return Err("the invite is for another workforce".to_string().into());
    }
    Ok(code)
}

/// Refuses what a session may not do, before anything is opened for it. A session acts in its
/// own workforce, and the calls that act for the principal are the principal's.
fn permit(caller: Caller, workforce: WorkforceId, call: &Call) -> Result<(), Failure> {
    let Caller::Session {
        workforce: own,
        session,
    } = caller
    else {
        return Ok(());
    };
    if own != workforce {
        return Err(format!(
            "session {} acts in workforce {} only, not in {}",
            session.short(),
            own.short(),
            workforce.short()
        )
        .into());
    }
    let principals =
        |what: &str| Err(format!("only the principal can {what}, not a session").into());
    match call {
        Call::State
        | Call::Event(_)
        | Call::Events { .. }
        | Call::ItemEvents(_)
        | Call::AgentEvents(_)
        | Call::Author { .. }
        | Call::SyncNow
        | Call::Presence
        | Call::MachineFaults
        | Call::Merges
        | Call::CacheUsage
        | Call::Permissions
        | Call::TargetCommit(_)
        | Call::AwaitedCommits
        | Call::FollowTranscript(_)
        | Call::SnapshotChanges { .. }
        | Call::EndSession { .. } => Ok(()),
        Call::Fork(_) => principals("found a fork"),
        Call::AdoptTarget { .. } => principals("adopt a rewritten target"),
        Call::TargetPushed => principals("push the target"),
        Call::RetryMerge(_) => principals("have a merge tried again"),
        Call::Join { .. } => principals("join a workforce"),
        Call::Follow(_) => principals("follow a workforce"),
        Call::StartSession { .. } => principals("start sessions"),
        Call::StopSession { .. } => principals("stop sessions"),
        Call::AnswerPermission { .. } => principals("answer permission requests"),
        Call::LiveDiff { .. } => principals("ask for a live diff"),
        Call::SnapshotDiff { .. } => principals("ask for the work at a comment"),
    }
}

/// Who writes what a connection of `caller` authors through the daemon of `device`.
fn actor(state: &State, device: DeviceKey, caller: Caller) -> Result<Actor, Failure> {
    match caller {
        Caller::Principal => state
            .principal_of(&device)
            .map(Actor::Principal)
            .ok_or_else(|| {
                "this machine's device is not bound to a member of the workforce"
                    .to_string()
                    .into()
            }),
        Caller::Session { session, .. } => state
            .session(session)
            .map(wf_core::session::Session::actor)
            .ok_or_else(|| format!("session {} is not in the workforce", session.short()).into()),
    }
}

/// A failed [`Reply`], which reads the same whatever the call was answered with.
fn failed(failure: &Failure) -> Answer {
    let reply = Reply::<&()>::Err(failure.clone());
    Answer::Reply(wf_core::encoding::encode(&reply).expect("a failure encodes"))
}

/// The events of the log that `keep` accepts, in log order, read a page at a time.
fn filtered_log(
    replica: &Replica<RedbStore>,
    keep: impl Fn(&State, &Event) -> bool,
) -> Result<Vec<Event>, wf_store::StoreError> {
    let mut kept = Vec::new();
    let mut position = 0;
    loop {
        let page = wf_store::EventStore::log_page(replica.store(), position, EVENTS_PER_PAGE)?;
        if page.is_empty() {
            return Ok(kept);
        }
        position += page.len() as u64;
        kept.extend(
            page.into_iter()
                .filter(|event| keep(replica.state(), event)),
        );
    }
}

async fn call(
    daemon: &Arc<Daemon>,
    caller: Caller,
    workforce: WorkforceId,
    loaded: &Arc<Loaded>,
    call: Call,
) -> Result<Answer, Failure> {
    let storage = &loaded.storage;
    let closed = |error: crate::StorageClosed| Failure::of(&error);
    match call {
        Call::State => {
            let encoded = storage
                .with(|replica| wf_core::encoding::encode(replica.state()))
                .await
                .map_err(closed)?
                .map_err(|error| Failure::of(&error))?;
            Ok(Answer::State(encoded))
        }
        Call::Event(id) => {
            let event = storage
                .with(move |replica| wf_store::EventStore::event(replica.store(), &id))
                .await
                .map_err(closed)?
                .map_err(|error| Failure::of(&error))?;
            reply(event)
        }
        Call::Events { from } => {
            let events = storage
                .with(move |replica| {
                    wf_store::EventStore::log_page(replica.store(), from, EVENTS_PER_PAGE)
                })
                .await
                .map_err(closed)?
                .map_err(|error| Failure::of(&error))?;
            reply(events)
        }
        Call::ItemEvents(items) => {
            let events = storage
                .item_events(items)
                .await
                .map_err(closed)?
                .map_err(|error| Failure::of(&error))?;
            reply(events)
        }
        Call::AgentEvents(agent) => {
            let events = storage
                .with(move |replica| {
                    filtered_log(replica, |state, event| {
                        state.agent_change(&agent, event).is_some()
                    })
                })
                .await
                .map_err(closed)?
                .map_err(|error| Failure::of(&error))?;
            reply(events)
        }
        Call::Author { body } => {
            let (body, scrubbed) = match caller {
                Caller::Session { session, .. } => {
                    let body = daemon.with_head(workforce, loaded, session, *body).await;
                    let (body, scrubbed) = daemon.scrub_body(loaded, Some(session), body).await;
                    (Box::new(body), scrubbed)
                }
                Caller::Principal => (body, Default::default()),
            };
            let signer = daemon.signer().clone();
            let now_ms = wf_store::now_ms();
            let event = storage
                .with(move |replica| {
                    let actor = actor(replica.state(), signer.key(), caller)?;
                    replica
                        .author(&signer, actor, now_ms, *body)
                        .map_err(|error| Failure::of(&error))
                })
                .await
                .map_err(closed)??;
            if let Caller::Session { session, .. } = caller {
                let transcript = daemon.launch.data_dir.transcript(&workforce, session);
                crate::scrub::note_scrubbed(&transcript, event.id(), scrubbed);
                daemon
                    .snapshot_at_comment(workforce, loaded, session, &event)
                    .await;
            }
            reply(event)
        }
        Call::SyncNow => {
            let own = daemon.device();
            let peers = storage
                .with(move |replica| {
                    peers_of(replica.state(), own)
                        .into_iter()
                        .map(|device| (device, device.fmt_short()))
                        .collect::<Vec<_>>()
                })
                .await
                .map_err(closed)?;
            if peers.is_empty() {
                return reply(Vec::<PeerSync>::new());
            }
            let node = daemon.node().await.map_err(|error| Failure::of(&error))?;
            let breaks = loaded.catch_up.breaks();
            let results = sync_all(&node, workforce, peers).await;
            loaded.removal_notice.hear(storage, own, &results).await;
            for result in &results {
                loaded
                    .catch_up
                    .tried(breaks, result.device, result.reached());
            }
            reply(results)
        }
        Call::Fork(genesis) => {
            daemon
                .create_fork(loaded, *genesis)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(())
        }
        Call::Join {
            code,
            profile,
            accepted,
        } => {
            let code = check_invite(&code, workforce)?;
            daemon
                .join(loaded, &code, profile, *accepted)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(())
        }
        Call::Follow(devices) => {
            let peers = devices
                .into_iter()
                .map(|device| (device, device.fmt_short()))
                .collect();
            let node = daemon.node().await.map_err(|error| Failure::of(&error))?;
            let results = sync_all(&node, workforce, peers).await;
            reply(results)
        }
        Call::Presence => reply(daemon.presence_now().0),
        Call::MachineFaults => reply(daemon.faults.current_in(workforce)),
        Call::Merges => {
            let mut merges = loaded.merges.progress();
            merges.extend(loaded.pull_requests.progress());
            reply(merges)
        }
        Call::AdoptTarget { target, commit } => {
            daemon
                .adopt_target(workforce, loaded, &target, commit)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(())
        }
        Call::TargetPushed => {
            loaded.targets.pushed.notify_one();
            reply(())
        }
        Call::RetryMerge(item) => {
            daemon
                .retry_merge_now(workforce, loaded, item)
                .map_err(|error| Failure::of(&error))?;
            reply(())
        }
        Call::CacheUsage => reply(daemon.cache_usage_of(workforce)),
        Call::AwaitedCommits => reply(loaded.commits.awaited()),
        Call::LiveDiff { item, since } => {
            let diff = daemon
                .live_diff(workforce, item, since)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(diff)
        }
        Call::SnapshotDiff { item, at } => {
            let diff = daemon
                .snapshot_diff(workforce, item, at)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(diff)
        }
        Call::SnapshotChanges {
            item,
            session,
            against,
            snapshot,
        } => {
            let request = wf_net::ChangesRequest {
                workforce,
                item,
                session,
                against,
                snapshot,
            };
            let diff = daemon
                .snapshot_changes(request)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(diff)
        }
        Call::FollowTranscript(session) => {
            let copy = daemon
                .follow_transcript(workforce, session)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(copy)
        }
        Call::TargetCommit(item) => {
            let commit = daemon
                .target_commit(workforce, loaded, item)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(commit)
        }
        Call::StartSession { agent, item, step } => {
            let state = daemon
                .snapshot(loaded)
                .await
                .map_err(|error| Failure::of(&error))?;
            let role = match state.review_to_start(item, step.as_ref()) {
                Some(role) => role.map_err(|error| Failure::of(&error))?,
                None if step.is_some() => {
                    return Err(format!(
                        "#{} awaits no review, so there is no step to review",
                        item.short()
                    )
                    .into());
                }
                None => SessionRole::Work,
            };
            let session = daemon
                .start_session_by_hand(workforce, loaded, agent, item, role)
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(session)
        }
        Call::Permissions => reply(daemon.held.list(workforce)),
        Call::AnswerPermission {
            session,
            since_ms,
            answer,
        } => daemon
            .held
            .answer(session, since_ms, answer)
            .map_err(|refused| Failure::of(&refused))
            .and_then(reply),
        Call::EndSession { finish } => {
            let Caller::Session { session, .. } = caller else {
                return Err(
                    "only a session ends itself; the principal stops a session instead"
                        .to_string()
                        .into(),
                );
            };
            daemon
                .finish_session(workforce, loaded, session, SessionEnd::Finish(finish))
                .await
                .map_err(|error| Failure::of(&error))
                .and_then(reply)
        }
        Call::StopSession { session, after } => {
            daemon
                .finish_session(
                    workforce,
                    loaded,
                    session,
                    SessionEnd::Interruption(Interruption::Stop(after)),
                )
                .await
                .map_err(|error| Failure::of(&error))?;
            reply(())
        }
    }
}

#[cfg(test)]
mod tests {
    use wf_core::id::{EventId, SessionId};
    use wf_core::lifecycle::AfterStop;
    use wf_core::testing::*;
    use wf_harness::Permission;

    use super::*;
    use crate::proto::{read_message, read_state_parts};

    #[tokio::test]
    async fn an_encoded_state_of_any_size_arrives_as_it_was_sent() {
        let frame = wf_net::frame::MAX_FRAME_LEN as usize;
        for size in [1, frame, frame + 1, 2 * frame + 1] {
            let encoded: Vec<u8> = (0..=250u8).cycle().take(size).collect();
            let (mut daemon, client) = UnixStream::pair().unwrap();
            let mut client = client.into_std().unwrap();
            client.set_nonblocking(false).unwrap();
            let reader = tokio::task::spawn_blocking(move || {
                let parts: Reply<u32> = read_message(&mut client).unwrap();
                read_state_parts(&mut client, parts.unwrap()).unwrap()
            });
            write_state(&mut daemon, &encoded).await.unwrap();
            assert!(reader.await.unwrap() == encoded, "{size} bytes");
        }
    }

    fn session_of(workforce: WorkforceId, session: SessionId) -> Caller {
        Caller::Session { workforce, session }
    }

    #[test]
    fn a_session_cannot_make_the_principals_calls_or_act_in_another_workforce() {
        let workforce = WorkforceId::from(EventId::of(b"workforce"));
        let session = SessionId::from(EventId::of(b"session"));
        let caller = session_of(workforce, session);
        let principals = [
            Call::AnswerPermission {
                session,
                since_ms: 0,
                answer: Permission::Allow,
            },
            Call::StopSession {
                session,
                after: AfterStop::Hold,
            },
            Call::Follow(Vec::new()),
            Call::RetryMerge(wf_core::id::TaskId::from(EventId::of(b"item"))),
            Call::StartSession {
                agent: wf_core::name::AgentName::new("coder").unwrap(),
                item: wf_core::id::TaskId::from(EventId::of(b"item")),
                step: None,
            },
        ];
        for call in &principals {
            assert!(permit(caller, workforce, call).is_err());
            assert!(permit(Caller::Principal, workforce, call).is_ok());
        }
        assert!(permit(caller, workforce, &Call::State).is_ok());
        let other = WorkforceId::from(EventId::of(b"other"));
        assert!(permit(caller, other, &Call::State).is_err());
    }

    #[test]
    fn what_a_connection_authors_is_written_by_whom_it_acts_for() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let item = fixture.apply(&mut state, 0, 2_000, create("work"));
        fixture.apply(&mut state, 0, 3_000, define_agent("coder"));
        let started = fixture.apply(
            &mut state,
            0,
            4_000,
            start_session("coder", item.id().into()),
        );
        let session = SessionId::from(started.id());
        let device = fixture.devices[0].key();

        assert_eq!(
            actor(&state, device, Caller::Principal),
            Ok(fixture.founder_actor())
        );
        let agent = actor(&state, device, session_of(fixture.workforce(), session)).unwrap();
        assert!(matches!(agent, Actor::Agent { session: acting, .. } if acting == session));
        let unknown = SessionId::from(EventId::of(b"unknown"));
        assert!(actor(&state, device, session_of(fixture.workforce(), unknown)).is_err());
    }
}
