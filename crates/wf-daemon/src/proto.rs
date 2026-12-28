//! What the CLI and the daemon say to each other over the unix socket.
//!
//! The daemon serves the replica, not commands: the CLI asks for the state and for events, and
//! has the daemon author events, so rendering, drafts and prompts stay in the CLI. Frames are
//! length-prefixed postcard. The first message in each direction carries the protocol version,
//! so a CLI and a daemon from different builds refuse each other cleanly. The client's second
//! message is the token it presents, from which the daemon decides whom the connection acts for
//! ([`crate::caller`]); no request names an actor.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use wf_core::encoding;
use wf_core::event::{DeviceProfile, Event, EventBody, MemberAccepted};
use wf_core::id::{EventId, ItemId, SessionId, TaskId, WorkforceId};
use wf_core::identity::{AgentId, DeviceKey, Signed};
use wf_core::lifecycle::{AfterStop, Finish};
use wf_core::name::{AgentName, ReviewStepName};
use wf_core::policy::BranchName;
use wf_core::remedy::Remedy;
use wf_core::session::{CommentSnapshot, CommitId, GitOid};
use wf_harness::Permission;
use wf_net::frame::{FrameError, MAX_FRAME_LEN, blocking as frame};
use wf_net::{ChangesAnswer, DiffAnswer, WorkAt};

use crate::caller::{Caller, Token};
use crate::failure::Failure;
use crate::founding::Founding;

pub const PROTOCOL_VERSION: u32 = 70;

/// A frame holds this many events at most, so a long log does not need one huge frame.
pub const EVENTS_PER_PAGE: usize = 512;

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("socket failed")]
    Io(#[from] std::io::Error),
    #[error("message does not decode; the daemon may be another build than this one")]
    Encoding(#[from] encoding::EncodingError),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("the daemon speaks protocol {daemon}, this build speaks {client}")]
    VersionMismatch { daemon: u32, client: u32 },
}

impl ProtoError {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::Encoding(_) => Some(Remedy::run("restart it", "wf daemon restart")),
            Self::VersionMismatch { daemon, client } if daemon < client => {
                Some(Remedy::run("restart the daemon", "wf daemon restart"))
            }
            Self::VersionMismatch { .. } => Some(Remedy::new(
                "use the wf the daemon runs, which is newer than this one",
            )),
            Self::Io(_) | Self::Frame(_) => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
}

/// Sent after [`Hello`]: the token of the session the client runs in, or the principal token,
/// or nothing when it can read neither.
#[derive(Serialize, Deserialize)]
pub struct Credential {
    pub token: Option<Token>,
}

#[derive(Serialize, Deserialize)]
pub enum HelloReply {
    /// `device` is the device the daemon signs as, so that a client knows it without reading
    /// the device key, which agents are not let to. `caller` is whom the connection acts for.
    /// `pid` is the process that answers, so that stopping the daemon never signals a process
    /// the socket did not vouch for.
    Ready {
        version: u32,
        pid: u32,
        device: DeviceKey,
        caller: Caller,
    },
    /// Answered to [`Hello`] of another protocol version, without waiting for the [`Credential`].
    Refused { version: u32 },
    /// The token is none the daemon handed out, or there was none.
    Unrecognized,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    /// A call in `workforce`, which this machine has or is about to join or follow.
    Workforce { workforce: WorkforceId, call: Call },
    /// Founds a new workforce, whose id the daemon's device signature fixes, and starts serving
    /// it; answered with its `WorkforceId`. For the principal only.
    Found(Box<Founding>),
}

/// Each call is answered with a [`Reply`] of the type its documentation names. Only `State` is
/// answered with more than that one frame.
///
/// A connection that acts for a session makes calls in the session's workforce only: the reads
/// (`State`, `Event`, `Events`, `ItemEvents`, `AgentEvents`, `Presence`, `Permissions`,
/// `MachineFaults`, `Merges`, `CacheUsage`, `FollowTranscript`, `SnapshotChanges`), `Author`,
/// `SyncNow` and `EndSession`. `EndSession` is for sessions only; the other calls are for the
/// principal only.
#[derive(Serialize, Deserialize)]
pub enum Call {
    /// The [`wf_core::state::State`]: to read, not to take in events, because its
    /// [`wf_core::state::EventIndex`] is not part of it. It grows with the log past what one
    /// frame holds, so it is answered with the number of its parts, as `u32`, and then a frame
    /// for each part: the encoded state, cut every [`MAX_FRAME_LEN`] bytes.
    State,
    /// `Option<Event>`.
    Event(EventId),
    /// A page of the log: up to [`EVENTS_PER_PAGE`] events in the order the daemon applied them,
    /// starting at position `from`, as `Vec<Event>`. An empty page is the end.
    Events { from: u64 },
    /// The events of the log that can show in the activity of any of these items, in the order
    /// the daemon applied them, as `Vec<Event>` ([`wf_core::state::State::can_be_activity_of`]).
    ItemEvents(Vec<ItemId>),
    /// The events that defined or removed an agent, in the order the daemon applied them, as
    /// `Vec<Event>`.
    AgentEvents(AgentId),
    /// Checks the policy, signs with the device key of the daemon and stores the event, written
    /// by whom the connection acts for; answered with the `Event`.
    Author { body: Box<EventBody> },
    /// Syncs with every other bound device now; answered with a `Vec<PeerSync>`.
    SyncNow,
    /// Founds the workforce of this genesis as a fork of the one the request names, from what the
    /// daemon holds of it, and starts serving it; answered with `()`.
    Fork(Box<Event>),
    /// Joins the workforce of an invite code (`wfi2...`) as this machine's device, writing a
    /// profile for it, so the daemon's endpoint is the only one with its key; answered with `()`.
    /// With a member invite the device joins as the new member who signed `accepted`, whose
    /// principal key stays with the CLI.
    Join {
        code: String,
        profile: DeviceProfile,
        accepted: Box<Signed<MemberAccepted>>,
    },
    /// Starts taking in a workforce this machine does not have yet, from these devices, which may
    /// not be bound in it as far as this machine knows: how a device follows a fork it is only
    /// about to learn the members of. The history comes from the parent when it is stored here.
    /// Answered with a `Vec<PeerSync>`.
    Follow(Vec<DeviceKey>),
    /// When each device was last heard from and when the daemon started, as
    /// [`wf_core::claims::Presence`].
    Presence,
    /// Starts a session of `agent` on `item` by hand: a review
    /// of the named `step` (or of the only one open) when the item awaits a review, and a work
    /// session in the item's agent repository otherwise. Answered with its `SessionId`.
    StartSession {
        agent: AgentName,
        item: TaskId,
        step: Option<ReviewStepName>,
    },
    /// Ends the session the connection acts for after the agent's turn, as the agent says, and
    /// applies what follows from it to its item; answered with an [`EndAnswer`].
    EndSession { finish: Finish },
    /// Stops a live session of this machine now, for the principal; `after` says what keeps its
    /// item from starting again. Answered with `()`.
    StopSession {
        session: SessionId,
        after: AfterStop,
    },
    /// The permission requests that sessions of this machine wait to have answered, as
    /// `Vec<HeldPermission>`.
    Permissions,
    /// Answers the permission request of a session held since `since_ms`
    /// ([`HeldPermission::since_ms`]); answered with that `HeldPermission`.
    AnswerPermission {
        session: SessionId,
        since_ms: u64,
        answer: Permission,
    },
    /// What is wrong with the machine, as [`MachineFaults`](crate::MachineFaults): that the
    /// daemon's writes fail for lack of space, the harnesses whose sessions cannot run, and a
    /// target branch that shares no history with the tip the log names.
    MachineFaults,
    /// The approved work on its way to the target branch through this machine's merge task, as
    /// `Vec<MergeProgress>` in the order it is merged: the merge being made, then those that wait,
    /// then in merge mode `origin` the open pull requests this machine follows.
    Merges,
    /// What the caches in the agent repositories of the workforce took when the daemon last checked them
    /// against the budget of the machine config, as `Option<CacheUsage>`; `None` without a budget.
    CacheUsage,
    /// The work of an item as the device of its live work session shows it, for the principal;
    /// answered with a [`LiveDiff`]. `since` is where the work was in the last answer, which work
    /// still there is answered with [`DiffAnswer::Unchanged`].
    LiveDiff { item: TaskId, since: Option<WorkAt> },
    /// The work on an item at the snapshot a comment shows, as the device of the snapshot's
    /// session has it, for the principal; answered with a [`SnapshotDiff`].
    SnapshotDiff { item: TaskId, at: CommentSnapshot },
    /// The commit the target of the task is at, for the session to rebase its work onto before it
    /// submits; answered with a `CommitId`.
    TargetCommit(TaskId),
    /// The commits the log names that this device has not got yet, which what waits for them
    /// (a session, a review, a merge) waits for; answered with a `Vec<AwaitedCommit>`.
    AwaitedCommits,
    /// Follows the transcript of a session of another device for a while: the daemon keeps a copy
    /// of it at [`DataDir::transcript_copy`](crate::DataDir::transcript_copy) up to date while this
    /// is called again within some seconds. Answered with a [`TranscriptCopy`].
    FollowTranscript(SessionId),
    /// What the snapshot `snapshot` of `session` changed against `against`, the snapshot before it
    /// or the commit the session started on, as the device of the session has it; answered
    /// with a [`ChangesDiff`].
    SnapshotChanges {
        item: TaskId,
        session: SessionId,
        against: GitOid,
        snapshot: GitOid,
    },
    /// Writes `commit`, a rewrite of the branch `target`, as a move of it from the tip the log
    /// names; answered with `()`.
    AdoptTarget {
        target: BranchName,
        commit: CommitId,
    },
    /// The principal's checkout pushed a target to `<wf>/git`: the daemon follows it now, rather
    /// than when it next looks for a push nothing announced. Answered with `()`.
    TargetPushed,
    /// Tries to merge the approved work of the item, which this device could not merge
    /// ([`CannotMerge`](crate::CannotMerge)), now instead of at its retry time. Answered with `()`
    /// before the merge is made: `Merges` tells how far it is, `MachineFaults` if it fails again.
    RetryMerge(TaskId),
}

/// What a [`Call::LiveDiff`] came to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiveDiff {
    /// The device of the session answered, or this one did when the session runs here.
    Answer(DiffAnswer),
    /// The item has no live work session.
    NoSession,
    /// The device of the session could not be asked, for this reason: it could not be reached,
    /// refused, or runs another version of wf.
    NoAnswer { device: DeviceKey, reason: String },
}

/// What a [`Call::SnapshotDiff`] came to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotDiff {
    /// The device of the session answered, or this one did when the session ran here.
    Answer(DiffAnswer),
    /// The device of the session could not be asked, for this reason: it could not be reached,
    /// refused, or runs another version of wf.
    NoAnswer { device: DeviceKey, reason: String },
}

/// What a [`Call::SnapshotChanges`] came to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangesDiff {
    /// The device of the session answered, or this one did when the session ran here.
    Answer(ChangesAnswer),
    /// The device of the session could not be asked, for this reason: it could not be reached,
    /// refused, or runs another version of wf.
    NoAnswer { device: DeviceKey, reason: String },
}

/// What the copy of the transcript of a session of another device came to so far.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranscriptCopy {
    /// The device of the session has not answered yet, or the copy is still catching up.
    Fetching,
    /// The copy has what the transcript had when the device last answered; the session is live.
    CaughtUp,
    /// The session ended and the copy has all of its transcript.
    Complete,
    /// The device of the session could not be asked the last time; the copy has what came before.
    NoAnswer { device: DeviceKey, reason: String },
    /// The device of the session answered that it has no such session.
    NotHere { device: DeviceKey },
}

/// A request of an agent for permission to do something, held until the principal answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldPermission {
    pub session: SessionId,
    /// What it asks to do: the title of a tool call, or to connect to a domain.
    pub what: String,
    /// Why each decider of the machine passed it on to the principal, as `decider: why`.
    pub passed: Vec<String>,
    /// Milliseconds since the Unix epoch, by which the requests of a session are told apart.
    pub since_ms: u64,
}

/// What an `EndSession` call came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndAnswer {
    /// The session ends after the agent's turn.
    Ended,
    /// A submission is checked first: the daemon runs the checks named here on the merge of the
    /// work, and the session goes on until they are done. Its next prompt tells which failed;
    /// when they pass, it ends as the agent said.
    Checking {
        checks: Vec<wf_core::name::CommandName>,
    },
    /// A submission is refused while something written for the session was not told to it yet:
    /// this says what, and counts as told, since the agent reads it, or that it is on its way in a
    /// prompt sent during the turn.
    Untold { told: String },
}

/// What the daemon answers a [`Call`] with: what the call asks for, or why it failed. Each call
/// says what it is answered with, so the client decodes the reply as the type it expects.
pub type Reply<T> = Result<T, Failure>;

/// `$XDG_RUNTIME_DIR/workforce/daemon.sock`, falling back to the data directory.
pub fn socket_path(data_dir: &Path, runtime_dir: Option<&Path>) -> PathBuf {
    match runtime_dir {
        Some(runtime) => runtime.join("workforce").join("daemon.sock"),
        None => data_dir.join("daemon.sock"),
    }
}

pub fn write_message<W: Write, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> Result<(), ProtoError> {
    Ok(frame::write_frame(writer, message)?)
}

pub fn read_message<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, ProtoError> {
    Ok(frame::read_frame(reader)?)
}

/// The parts an encoded state is sent in, each the bytes of one frame.
pub(crate) fn state_parts(encoded: &[u8]) -> std::slice::Chunks<'_, u8> {
    encoded.chunks(MAX_FRAME_LEN as usize)
}

/// Reads the `count` parts of an encoded state and puts them together.
pub(crate) fn read_state_parts<R: Read>(reader: &mut R, count: u32) -> Result<Vec<u8>, ProtoError> {
    let mut encoded = Vec::new();
    for _ in 0..count {
        encoded.extend(frame::read_encoded_frame(reader)?);
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use wf_core::claims::Presence;
    use wf_core::id::EventId;
    use wf_core::identity::DeviceSigner;
    use wf_core::session::CommitId;
    use wf_core::testing::{golden_forking_state, golden_replaced_state, golden_state};

    use super::*;
    use crate::caches::CacheUsage;
    use crate::faults::MachineFaults;
    use crate::peers::{PeerOutcome, PeerSync};
    use crate::runner::{MergeProgress, MergeStep};

    /// The CLI decodes replies by the type each call names, and postcard is not self-describing,
    /// so a reply of another shape decodes into garbage or fails obscurely. The bytes below are
    /// the replies of one fixed fixture, one hash per call that carries a structure of its own.
    #[test]
    fn golden_reply_bytes() {
        let device = DeviceSigner::from_bytes(&[2; 32]).unwrap().key();
        let held = HeldPermission {
            session: SessionId::from_bytes([3; 32]),
            what: "bash: cargo test".into(),
            passed: vec!["rules: no rule".into()],
            since_ms: 5_000,
        };
        let peers = vec![
            PeerSync {
                device,
                label: "laptop".into(),
                outcome: PeerOutcome::Synced {
                    sent: 1,
                    received: 2,
                    rejected: 3,
                    route: Some(wf_net::Route::Relayed),
                },
            },
            PeerSync {
                device,
                label: "server".into(),
                outcome: PeerOutcome::NoAnswer("timed out".into()),
            },
        ];
        let (item, other) = (TaskId::from_bytes([6; 32]), TaskId::from_bytes([7; 32]));
        let merges = vec![
            MergeProgress {
                item,
                step: MergeStep::Checking {
                    check: wf_core::name::CommandName::new("test").unwrap(),
                    number: 2,
                    of: 4,
                    since_ms: 5_000,
                },
            },
            MergeProgress {
                item: other,
                step: MergeStep::Queued { behind: Some(item) },
            },
            MergeProgress {
                item,
                step: MergeStep::AwaitingChecks { since_ms: 5_000 },
            },
            MergeProgress {
                item,
                step: MergeStep::Merging,
            },
            MergeProgress {
                item,
                step: MergeStep::CheckingTarget {
                    check: wf_core::name::CommandName::new("test").unwrap(),
                    since_ms: 5_000,
                },
            },
            MergeProgress {
                item: other,
                step: MergeStep::AtOrigin {
                    url: "https://github.com/owner/repo/pull/12".into(),
                    waits_for: wf_core::lifecycle::OriginWait::Review,
                    auto_merge: crate::AutoMerge::Refused {
                        why: "auto-merge is not allowed".into(),
                    },
                },
            },
        ];
        let usage = Some(CacheUsage {
            used_bytes: 10,
            budget_bytes: 20,
        });
        let work = wf_net::Work {
            target: "main".into(),
            head: CommitId::Git("0123456789abcdef0123456789abcdef01234567".parse().unwrap()),
            committed: "diff --git a/f b/f\n".into(),
            uncommitted: Some(wf_net::Uncommitted {
                snapshot: "89abcdef0123456789abcdef0123456789abcdef".parse().unwrap(),
                diff: "diff --git a/g b/g\n".into(),
            }),
        };
        let snapshot_diffs = vec![
            SnapshotDiff::Answer(DiffAnswer::Work(work.clone())),
            SnapshotDiff::NoAnswer {
                device,
                reason: "timed out".into(),
            },
        ];
        let live_diffs = vec![
            LiveDiff::Answer(DiffAnswer::Work(work)),
            LiveDiff::NoSession,
            LiveDiff::NoAnswer {
                device,
                reason: "timed out".into(),
            },
        ];
        let changes = vec![
            ChangesDiff::Answer(ChangesAnswer::Changes("diff --git a/g b/g\n".into())),
            ChangesDiff::Answer(ChangesAnswer::NotHere),
            ChangesDiff::NoAnswer {
                device,
                reason: "timed out".into(),
            },
        ];
        let copies = vec![
            TranscriptCopy::Fetching,
            TranscriptCopy::CaughtUp,
            TranscriptCopy::Complete,
            TranscriptCopy::NoAnswer {
                device,
                reason: "timed out".into(),
            },
            TranscriptCopy::NotHere { device },
        ];
        let state = encoding::encode(&(
            golden_state(),
            golden_forking_state(),
            golden_replaced_state(),
        ))
        .unwrap();
        let replies: Vec<(&str, Vec<u8>)> = vec![
            (
                "State",
                [encoding::encode(&Reply::Ok(1u32)).unwrap(), state].concat(),
            ),
            (
                "Permissions",
                encoding::encode(&Reply::Ok(vec![held])).unwrap(),
            ),
            ("SyncNow", encoding::encode(&Reply::Ok(peers)).unwrap()),
            (
                "MachineFaults",
                encoding::encode(&Reply::Ok(MachineFaults::default())).unwrap(),
            ),
            ("Merges", encoding::encode(&Reply::Ok(merges)).unwrap()),
            ("CacheUsage", encoding::encode(&Reply::Ok(usage)).unwrap()),
            (
                "Presence",
                encoding::encode(&Reply::Ok(Presence::new(1_000, [(device, 2_000)]))).unwrap(),
            ),
            (
                "LiveDiff",
                encoding::encode(&Reply::Ok(live_diffs)).unwrap(),
            ),
            (
                "SnapshotDiff",
                encoding::encode(&Reply::Ok(snapshot_diffs)).unwrap(),
            ),
            (
                "FollowTranscript",
                encoding::encode(&Reply::Ok(copies)).unwrap(),
            ),
            (
                "SnapshotChanges",
                encoding::encode(&Reply::Ok(changes)).unwrap(),
            ),
            (
                "failure",
                encoding::encode(&Reply::<()>::Err(golden_failure())).unwrap(),
            ),
        ];
        let hashes: Vec<(&str, usize, String)> = replies
            .iter()
            .map(|(call, bytes)| (*call, bytes.len(), EventId::of(bytes).to_string()))
            .collect();
        let pinned = GOLDEN_REPLIES.to_vec();
        let found: Vec<(&str, usize, &str)> = hashes
            .iter()
            .map(|(call, len, hash)| (*call, *len, hash.as_str()))
            .collect();
        assert_eq!(
            (PROTOCOL_VERSION, found),
            (GOLDEN_PROTOCOL_VERSION, pinned),
            "the encoded shape of a daemon reply or of `State` changed. Bump `PROTOCOL_VERSION` \
             and `SNAPSHOT_FORMAT` in wf-store/src/replica.rs, then update \
             `GOLDEN_PROTOCOL_VERSION` and `GOLDEN_REPLIES` here and `GOLDEN_SNAPSHOT` there to \
             what these tests print"
        );
    }

    fn golden_failure() -> Failure {
        Failure::of(&crate::data_dir::DataDirError::DaemonRuns("import".into()))
    }

    /// Names each `Call` variant for the golden requests. The match has no wildcard, so a new
    /// variant fails to compile here: add its arm, raise `CALL_VARIANTS` and add a request for
    /// it to `golden_request_bytes`.
    fn golden_name(call: &Call) -> &'static str {
        match call {
            Call::State => "State",
            Call::Event(_) => "Event",
            Call::Events { .. } => "Events",
            Call::ItemEvents(_) => "ItemEvents",
            Call::AgentEvents(_) => "AgentEvents",
            Call::Author { .. } => "Author",
            Call::SyncNow => "SyncNow",
            Call::Fork(_) => "Fork",
            Call::Join { .. } => "Join",
            Call::Follow(_) => "Follow",
            Call::Presence => "Presence",
            Call::StartSession { .. } => "StartSession",
            Call::EndSession { .. } => "EndSession",
            Call::StopSession { .. } => "StopSession",
            Call::Permissions => "Permissions",
            Call::AnswerPermission { .. } => "AnswerPermission",
            Call::MachineFaults => "MachineFaults",
            Call::Merges => "Merges",
            Call::AdoptTarget { .. } => "AdoptTarget",
            Call::TargetPushed => "TargetPushed",
            Call::RetryMerge(_) => "RetryMerge",
            Call::CacheUsage => "CacheUsage",
            Call::LiveDiff { .. } => "LiveDiff",
            Call::SnapshotDiff { .. } => "SnapshotDiff",
            Call::TargetCommit(_) => "TargetCommit",
            Call::AwaitedCommits => "AwaitedCommits",
            Call::FollowTranscript(_) => "FollowTranscript",
            Call::SnapshotChanges { .. } => "SnapshotChanges",
        }
    }

    /// The number of arms of [`golden_name`].
    const CALL_VARIANTS: usize = 28;

    /// A [`Request`] is decoded by the daemon the way a reply is by the CLI, so a `Call` that
    /// gained, lost or reordered a variant or a field shifts the bytes of every call after it.
    /// One request per call, from fixed keys; the events inside are pinned by their own tests.
    #[test]
    fn golden_request_bytes() {
        use wf_core::event::DeviceProfile;
        use wf_core::identity::PrincipalSigner;
        use wf_core::testing::{Fixture, comment};

        let fixture = Fixture::new(2);
        let state = fixture.state();
        let item = TaskId::from_bytes([1; 32]);
        let device = DeviceSigner::from_bytes(&[2; 32]).unwrap().key();
        let fork = fixture.fork(&state, &PrincipalSigner::generate([9; 32]), 3_000);
        let profile = DeviceProfile {
            name: "laptop".into(),
            hardware: "gpu, os:linux".into(),
            agents: [(AgentName::new("claude").unwrap(), 2)].into(),
            max_sessions: 4,
        };
        let calls: Vec<Call> = vec![
            Call::State,
            Call::Event(EventId::from_bytes([4; 32])),
            Call::Events { from: 7 },
            Call::ItemEvents(vec![item.into()]),
            Call::AgentEvents(AgentId {
                principal: PrincipalSigner::generate([9; 32]).key(),
                name: AgentName::new("claude").unwrap(),
            }),
            Call::Author {
                body: Box::new(comment(item, "why")),
            },
            Call::SyncNow,
            Call::Fork(Box::new(fork)),
            Call::Join {
                code: "wfi1abc".into(),
                profile: profile.clone(),
                accepted: Box::new(
                    Signed::sign(
                        &PrincipalSigner::generate([9; 32]),
                        None,
                        MemberAccepted {
                            invite: EventId::of(b"invite"),
                            device,
                        },
                    )
                    .unwrap(),
                ),
            },
            Call::Follow(vec![device]),
            Call::Presence,
            Call::StartSession {
                agent: AgentName::new("claude").unwrap(),
                item,
                step: None,
            },
            Call::EndSession {
                finish: Finish::Submit {
                    note: Some("done".into()),
                    message: Some("Parse durations".into()),
                },
            },
            Call::StopSession {
                session: SessionId::from_bytes([3; 32]),
                after: AfterStop::Block {
                    note: Some("wrong approach".into()),
                },
            },
            Call::Permissions,
            Call::AnswerPermission {
                session: SessionId::from_bytes([3; 32]),
                since_ms: 5_000,
                answer: Permission::Allow,
            },
            Call::MachineFaults,
            Call::Merges,
            Call::CacheUsage,
            Call::LiveDiff {
                item,
                since: Some(wf_net::WorkAt {
                    head: CommitId::Git(
                        "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
                    ),
                    snapshot: Some("89abcdef0123456789abcdef0123456789abcdef".parse().unwrap()),
                }),
            },
            Call::SnapshotDiff {
                item,
                at: CommentSnapshot::Parked {
                    session: SessionId::from_bytes([3; 32]),
                    blocker: wf_core::id::CommentId::from_bytes([5; 32]),
                },
            },
            Call::TargetCommit(item),
            Call::AwaitedCommits,
            Call::FollowTranscript(SessionId::from_bytes([3; 32])),
            Call::SnapshotChanges {
                item,
                session: SessionId::from_bytes([3; 32]),
                against: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
                snapshot: "89abcdef0123456789abcdef0123456789abcdef".parse().unwrap(),
            },
            Call::AdoptTarget {
                target: wf_core::testing::main_branch(),
                commit: CommitId::Git("0123456789abcdef0123456789abcdef01234567".parse().unwrap()),
            },
            Call::TargetPushed,
            Call::RetryMerge(item),
        ];
        assert_eq!(
            calls.len(),
            CALL_VARIANTS,
            "`Call` has a variant without a request in `golden_request_bytes`"
        );
        let names: std::collections::BTreeSet<_> = calls.iter().map(golden_name).collect();
        assert_eq!(
            names.len(),
            CALL_VARIANTS,
            "two requests are for the same call"
        );
        let founder = PrincipalSigner::generate([9; 32]);
        let genesis = wf_core::event::Genesis {
            name: "acme".into(),
            founder: wf_core::identity::MemberSeed {
                principal: founder.key(),
                handle: wf_core::name::Handle::new("ada").unwrap(),
                devices: vec![device],
                previous: Vec::new(),
            },
            members: Vec::new(),
            policy: wf_core::policy::DEFAULT_POLICY_TOML.into(),
            forked_from: None,
        };
        let found = Request::Found(Box::new(Founding {
            genesis: wf_core::identity::Signed::sign(&founder, None, genesis).unwrap(),
            profile,
            agents: Vec::new(),
            checkout: Some("/home/ada/acme".into()),
        }));
        let requests = calls
            .into_iter()
            .map(|call| {
                let name = golden_name(&call);
                let request = Request::Workforce {
                    workforce: fixture.workforce(),
                    call,
                };
                (name, request)
            })
            .chain([("Found", found)]);
        let hashes: Vec<(&str, usize, String)> = requests
            .map(|(name, request)| {
                let bytes = encoding::encode(&request).unwrap();
                (name, bytes.len(), EventId::of(&bytes).to_string())
            })
            .collect();
        let found: Vec<(&str, usize, &str)> = hashes
            .iter()
            .map(|(call, len, hash)| (*call, *len, hash.as_str()))
            .collect();
        assert_eq!(
            (PROTOCOL_VERSION, found),
            (GOLDEN_PROTOCOL_VERSION, GOLDEN_REQUESTS.to_vec()),
            "the encoded shape of a `Request` changed. Bump `PROTOCOL_VERSION`, then update \
             `GOLDEN_PROTOCOL_VERSION` and `GOLDEN_REQUESTS` here to what this test prints"
        );
    }

    const GOLDEN_REQUESTS: [(&str, usize, &str); 29] = [
        (
            "State",
            35,
            "wmhhbnt7jagidgoyyxdvjwkh2f3ofb2oonl7l35qi6w2jo7dirhq",
        ),
        (
            "Event",
            68,
            "hgyj24c5kbshxruvwm4323f3aeozdsb2lbh5g23wdlrpd65zkjia",
        ),
        (
            "Events",
            36,
            "wsbmlzyetctgo4ug2ttwuf44uoysumqons63ebm2mnlhyhtip5ra",
        ),
        (
            "ItemEvents",
            69,
            "7flanz6jucsqkutceekgpc4qtnqfzl4uqzyptkozrvm5wpdzvd4q",
        ),
        (
            "AgentEvents",
            75,
            "eoxlstp4ysijt7refndizfd5iv76oe7xzaxkxsvc4w72zw3xypqa",
        ),
        (
            "Author",
            79,
            "cywygvmnc3utttexq6d2vlc5m2f64b5rofowvq66n5qjkxfnwnzq",
        ),
        (
            "SyncNow",
            35,
            "ihny2nb5pveclzeqrx6njpud43z4xmmklkfzrlywmp7lkroyosoa",
        ),
        (
            "Fork",
            1400,
            "cdqgbjyzegdqx6iw6ttxxqzcywkgcj4qdfx4cle6b65x4yijnada",
        ),
        (
            "Join",
            237,
            "6ydusxiipcjufqyx7nlqy5vnwdad5ecwvkxte3fto6vmqrdi6dvq",
        ),
        (
            "Follow",
            69,
            "mlahcktoe3hjmf2t6zz6ifnvyybizfrmq2h376q2lnzbpawbzbia",
        ),
        (
            "Presence",
            35,
            "r6eercugcutvskgpclmbgjeraigpyebesseapwht6p4v3andam6q",
        ),
        (
            "StartSession",
            76,
            "2gvqrhe2hkghduadlm5q5itn6l3kjn4vxaj76vufn7gksag5y4dq",
        ),
        (
            "EndSession",
            59,
            "hjv4xq7tmo7iqwidl5eyptsknb34zh4phbbxqy536cmsag7omurq",
        ),
        (
            "StopSession",
            85,
            "tb6nvfohowy2ch7wjux6oymi5eswn2cnw54dddw46eozonvkerkq",
        ),
        (
            "Permissions",
            35,
            "efccoavnsn7paxfs72txpfpcbassrvpshuzyzzj4gplz2tc3okzq",
        ),
        (
            "AnswerPermission",
            71,
            "utzpg2qewpstxxbaw2w6c5n2737zhbrmjbokdck7urzituxzzbra",
        ),
        (
            "MachineFaults",
            35,
            "qh4suuiohwwrlusrrzish5uiexlmeyufohgrl3i7g6mkymlbcvaq",
        ),
        (
            "Merges",
            35,
            "6d2f6achom5a5dpgphsu7qqielfzolezhaefoos4j2j34fmsh3tq",
        ),
        (
            "CacheUsage",
            35,
            "kx5wfw3ccjohtufybabcurnuwj6qaf2jxg3bd4mumziikusms6la",
        ),
        (
            "LiveDiff",
            113,
            "cum2r57kswkqltvywk7y5rllxtdiqosxv2if6lne65sf2perherq",
        ),
        (
            "SnapshotDiff",
            135,
            "oibocfmcuq642pvpmsn3xyurji22duuteoenpn4hwu45xlhwjdsa",
        ),
        (
            "TargetCommit",
            68,
            "qtnzq6455w2lnb4ppll5kv57ov7jxf5gli6h4gpls4yjofl62rza",
        ),
        (
            "AwaitedCommits",
            35,
            "bwzk4unazetprgc4j25dpscyugacbcpgxu4pybr7xy5kwxleacqq",
        ),
        (
            "FollowTranscript",
            68,
            "za6llotg76fxm6kanjdy7shlh3ckgnx2q7dyleg72b7riahoxf2q",
        ),
        (
            "SnapshotChanges",
            143,
            "a54ebvozrwzt5dckhd2l2xoxs7sefys7a5n2moa6i4hoexgyq4sq",
        ),
        (
            "AdoptTarget",
            62,
            "s7ql6xndhq237uovsnv2tqycuqkszgw2tgffmvy6l7gaefyrn2xa",
        ),
        (
            "TargetPushed",
            35,
            "fc6x6ndvgscswmgv5eiyjjtpz2fde6hn2gttmxmqpbe2rl3fruzq",
        ),
        (
            "RetryMerge",
            68,
            "4lxuomhu72l35dvdapssub76qvf4eo6f2vcjvnwzwvjhbt3rugzq",
        ),
        (
            "Found",
            1058,
            "h25kfyqfpfgr5xgwx2qqoakidxghq7475nxpb2nzn2mypczbnqdq",
        ),
    ];

    const GOLDEN_PROTOCOL_VERSION: u32 = 70;
    const GOLDEN_REPLIES: [(&str, usize, &str); 12] = [
        (
            "State",
            20905,
            "cspykrqx4tqqondc2xlepkv4tujchbnswnorkwxxw6dbqfmv4cbq",
        ),
        (
            "Permissions",
            70,
            "7qisyjr6gciokcbsilk3l2jk7slnlgqqrum4urcz47hx3c3kj5hq",
        ),
        (
            "SyncNow",
            99,
            "5eegy7w4py3hkv27bcfyq2dg45quuxy7dzfjwaw5uhf33nb45y6a",
        ),
        (
            "MachineFaults",
            12,
            "py7p7hxxme5fanaowethp3qdxa5mowp4xkn3gjyf6bzervlni45q",
        ),
        (
            "Merges",
            324,
            "utoa3pdvef5qxytfonf2gsh7ndoojnc56yg2wczntam2ba2pns3a",
        ),
        (
            "CacheUsage",
            4,
            "4jbsfkwgblpmpv53kehzpspv6karstuuedmhfclxlcsqy7rt4whq",
        ),
        (
            "Presence",
            39,
            "ihkffobvfi4c55lxe4x6fzf6hoef42zffuv4seleatghl3tyubya",
        ),
        (
            "LiveDiff",
            138,
            "57bszhealnxdvw4g7c55wy3ozxnb2wu6r3fxjwopbd4kb7zu3mcq",
        ),
        (
            "SnapshotDiff",
            137,
            "c73yg5giu3d5ren5vbeo757mf6gy3mh6jy6d3nfvlbgimpzgk6jq",
        ),
        (
            "FollowTranscript",
            83,
            "vaxmg5axvomfa554367wzu273glut2jsfeyzofvloduhhfeqt73q",
        ),
        (
            "SnapshotChanges",
            70,
            "wubphhgxkxtaaxzfu4vrnnbxdwshssdvh5dgs5sqgaayurfyezaa",
        ),
        (
            "failure",
            89,
            "7gw6acq3zyz5xmyvpukhfupahoy6g3smjx7p6zjyzhgnhbfl7u6a",
        ),
    ];
}
