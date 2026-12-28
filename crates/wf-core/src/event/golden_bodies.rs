//! Every body tag decodes from the bytes this event version writes.
//!
//! `golden_bodies.txt` holds, per tag in `mod tag`, one whole event as `<tag> <hex>`. A line
//! never changes while the event version stays: a change that makes one fail to decode would make
//! every stored event of that tag fail. Until v1 such a change is a format break instead: a new
//! event version, a new file, and `wf import --resign` for the logs written before (SPEC §17.7).
//! Lines are made with `cargo test -p wf-core print_golden_bodies -- --ignored --nocapture`.

use super::*;
use crate::identity::{InviteSigner, PrincipalSigner};
use crate::name::{CommandName, Handle, ReviewStepName};
use crate::session::AgentRole;

const FIXTURE: &str = include_str!("golden_bodies.txt");

/// Every tag of `mod tag`. A tag missing here is not covered; the test below fails for one that
/// has no line.
const ALL_TAGS: [u16; 37] = [
    tag::GENESIS,
    tag::POLICY_SET,
    tag::AGENT_DEFINED,
    tag::AGENT_REMOVED,
    tag::INVITE_CREATED,
    tag::DEVICE_BOUND,
    tag::DEVICE_PROFILE,
    tag::FORK_ANNOUNCED,
    tag::TASK_CREATED,
    tag::TASK_EDITED,
    tag::TASK_MOVED,
    tag::TASK_LINKED,
    tag::ITEM_ARCHIVED,
    tag::ITEM_UNARCHIVED,
    tag::COMMENTED,
    tag::SESSION_STARTED,
    tag::SESSION_ENDED,
    tag::REVIEWED,
    tag::MERGED,
    tag::TARGET_MOVED,
    tag::MERGE_CLAIMED,
    tag::WORKFORCE_RENAMED,
    tag::SESSION_USAGE,
    tag::MENTIONS_READ,
    tag::MEMBER_JOINED,
    tag::SESSION_TIME,
    tag::CHECK_RUN,
    tag::BUNDLE_CREATED,
    tag::BUNDLE_EDITED,
    tag::BUNDLE_MOVED,
    tag::HOLD_PLACED,
    tag::HOLD_LIFTED,
    tag::DRAFT_READ,
    tag::DEVICE_REMOVED,
    tag::OWNER_ADDED,
    tag::OWNER_REMOVED,
    tag::MEMBER_REMOVED,
];

fn fixture_lines() -> Vec<(u16, Vec<u8>)> {
    FIXTURE
        .lines()
        .map(|line| {
            let (tag, hex) = line.split_once(' ').expect("a line is `<tag> <hex>`");
            (
                tag.parse().expect("the tag is a number"),
                data_encoding::HEXLOWER.decode(hex.as_bytes()).unwrap(),
            )
        })
        .collect()
}

fn body_tag(event: &Event) -> u16 {
    let tagged: TaggedBody =
        encoding::decode(&encoding::encode(&event.content.body).unwrap()).unwrap();
    tagged.tag
}

#[test]
fn every_tag_decodes_from_its_golden_event_and_encodes_to_the_same_bytes() {
    for (tag, bytes) in fixture_lines() {
        let event = Event::decode(&bytes).unwrap_or_else(|error| panic!("tag {tag}: {error}"));
        assert!(
            !matches!(event.content.body, EventBody::Unknown { .. }),
            "tag {tag}: the payload no longer decodes"
        );
        assert_eq!(
            body_tag(&event),
            tag,
            "tag {tag}: decoded under another tag"
        );
        assert_eq!(
            event.encode().unwrap(),
            bytes,
            "tag {tag}: re-encoded to other bytes"
        );
        event
            .verify_signature()
            .unwrap_or_else(|error| panic!("tag {tag}: {error}"));
    }
}

#[test]
fn every_tag_has_a_golden_event() {
    let covered: Vec<u16> = fixture_lines().iter().map(|(tag, _)| *tag).collect();
    for tag in ALL_TAGS.into_iter() {
        assert!(
            covered.contains(&tag),
            "tag {tag} has no line in golden_bodies.txt"
        );
    }
}

/// A body or a variant that is new here was skipped by the version before, whose snapshots lack
/// what it says.
#[test]
fn a_new_golden_event_comes_with_a_new_fold_version() {
    assert_eq!(
        (
            crate::state::FOLD_VERSION,
            EventId::of(FIXTURE.as_bytes()).to_string().as_str()
        ),
        GOLDEN_FIXTURE,
        "golden_bodies.txt changed. Bump `FOLD_VERSION` in state.rs, then update `GOLDEN_FIXTURE` \
         here to what this test prints"
    );
}

const GOLDEN_FIXTURE: (u32, &str) = (13, "66fu7ois3re3vjwgr5cuqf6of24yva5yp2kcin6rhm5an5svxvhq");

fn bodies() -> Vec<EventBody> {
    let principal = PrincipalSigner::from_bytes(&[1; 32]).unwrap();
    let device = DeviceSigner::from_bytes(&[2; 32]).unwrap();
    let invite = InviteSigner::generate([6; 32]);
    let workforce = WorkforceId::from(EventId::of(b"workforce"));
    let item = TaskId::from_bytes([1; 32]);
    let session = SessionId::from_bytes([2; 32]);
    let bundle = BundleId::from_bytes([7; 32]);
    let comment = CommentId::from_bytes([3; 32]);
    let commit = CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap());
    let agent = AgentName::new("coder").unwrap();
    let seed = MemberSeed {
        principal: principal.key(),
        handle: Handle::new("ada").unwrap(),
        devices: vec![device.key()],
        previous: vec![],
    };
    fn signed_by<T: Serialize>(
        principal: &PrincipalSigner,
        workforce: WorkforceId,
        statement: T,
    ) -> Signed<T> {
        Signed::sign(principal, Some(workforce), statement).unwrap()
    }
    vec![
        EventBody::Genesis(
            Signed::sign(
                &principal,
                None,
                Genesis {
                    name: "demo".into(),
                    founder: seed,
                    members: vec![],
                    policy: "[merge]\ntarget = \"main\"\n".into(),
                    forked_from: Some(ForkPoint {
                        workforce,
                        heads: vec![EventId::of(b"head")],
                    }),
                },
            )
            .unwrap(),
        ),
        EventBody::PolicySet(signed_by(
            &principal,
            workforce,
            PolicySet {
                policy: "[merge]\ntarget = \"trunk\"\n".into(),
                hlc: Hlc::next_after(Hlc::ZERO, 1_000).unwrap(),
            },
        )),
        EventBody::AgentDefined(AgentDefined {
            name: agent.clone(),
            harness: HarnessName::new("claude").unwrap(),
            model: Some("opus".into()),
            capabilities: vec![Requirement::new("gpu").unwrap()],
            roles: [AgentRole::Work, AgentRole::Supervise].into(),
            autonomy: Autonomy::default(),
            instructions: Some("Be brief.".into()),
        }),
        EventBody::AgentRemoved(AgentRemoved {
            name: agent.clone(),
        }),
        EventBody::InviteCreated(signed_by(
            &principal,
            workforce,
            InviteCreated {
                kind: InviteKind::Device,
                invite: invite.key(),
                expires_ms: 5_000,
            },
        )),
        EventBody::DeviceBound(DeviceBound {
            invite: EventId::of(b"invite"),
            proof: invite
                .prove(workforce, EventId::of(b"invite"), device.key())
                .unwrap(),
        }),
        EventBody::DeviceProfile(DeviceProfile {
            name: "laptop".into(),
            hardware: "gpu, os:linux".into(),
            agents: BTreeMap::from([(agent.clone(), 2)]),
            max_sessions: 4,
        }),
        EventBody::ForkAnnounced(signed_by(
            &principal,
            workforce,
            ForkAnnounced {
                to: workforce,
                members: vec![principal.key()],
            },
        )),
        EventBody::TaskCreated(TaskCreated {
            title: "t".into(),
            body: "- [ ] step".into(),
            priority: Some(Priority::P2),
            labels: vec![Label::new("db").unwrap()],
            requires: vec![Requirement::new("gpu").unwrap()],
            review: Some(ReviewLevelName::new("strict").unwrap()),
            recovery: Some(RecoveryLevelName::new("diagnose").unwrap()),
            bundle: Some(bundle),
            depends_on: vec![item],
            target: Some(BranchName::new("release/2.0").unwrap()),
            state: TaskState::Draft,
        }),
        EventBody::TaskEdited(TaskEdited {
            task: item,
            changes: vec![Change::Title("new".into()), Change::Priority(None)],
        }),
        EventBody::TaskMoved(TaskMoved {
            task: item,
            to: TaskState::Active,
            by_session: Some(session),
            because: Some(comment),
        }),
        EventBody::TaskLinked(TaskLinked {
            task: item,
            depends_on: SetChange::Remove {
                value: TaskId::from_bytes([4; 32]),
                observed: vec![EventId::from_bytes([5; 32])],
            },
        }),
        EventBody::ItemArchived(ItemRef { item: item.into() }),
        EventBody::ItemUnarchived(ItemRef { item: item.into() }),
        EventBody::Commented(Commented {
            item: item.into(),
            text: "why".into(),
            kind: CommentKind::ChangeRequest,
            resolves: vec![comment],
            step: Some(StepId::of("step")),
            lines: Some(LineAnchor {
                commit,
                path: "src/lib.rs".into(),
                side: DiffSide::New,
                first: 12,
                last: 13,
                quote: "+fn f() {}".into(),
            }),
            head: Some(commit),
        }),
        EventBody::Commented(Commented {
            kind: CommentKind::CommitMessage,
            ..Commented::plain(item.into(), "Parse durations")
        }),
        EventBody::SessionStarted(SessionStarted {
            agent: agent.clone(),
            task: item,
            role: SessionRole::Review {
                commit: Some(commit),
                step: Some(ReviewStepName::new("security").unwrap()),
            },
        }),
        EventBody::SessionEnded(SessionEnded {
            session,
            reason: EndReason::Submitted,
            because: Some(comment),
            head: Some(commit),
        }),
        EventBody::Reviewed(Reviewed {
            task: item,
            commit: Some(commit),
            verdict: Verdict::RequestChanges,
            because: Some(comment),
            round_limit_reached: Some(3),
        }),
        EventBody::Merged(Merged {
            task: item,
            reviewed: commit,
            commit,
            target: BranchName::new("main").unwrap(),
            onto: Some(commit),
        }),
        EventBody::TargetMoved(TargetMoved {
            target: BranchName::new("main").unwrap(),
            commit,
            onto: commit,
        }),
        EventBody::MergeClaimed(MergeClaimed { task: item, commit }),
        EventBody::WorkforceRenamed(signed_by(
            &principal,
            workforce,
            WorkforceRenamed {
                name: "renamed".into(),
                hlc: Hlc::next_after(Hlc::ZERO, 1_000).unwrap(),
            },
        )),
        EventBody::SessionUsage(SessionUsage {
            session,
            usage: Usage {
                counting: 1,
                tokens: vec![
                    crate::usage::ModelTokens {
                        model: Some("claude-opus-5-5".into()),
                        tokens: crate::usage::Tokens {
                            input: 262,
                            output: 122_513,
                            thought: 0,
                            cache_read: 23_392_234,
                            cache_write: 275_024,
                        },
                    },
                    crate::usage::ModelTokens {
                        model: None,
                        tokens: crate::usage::Tokens {
                            input: 1,
                            output: 2,
                            thought: 3,
                            cache_read: 4,
                            cache_write: 5,
                        },
                    },
                ],
                cost: BTreeMap::from([("USD".into(), 9_330_238)]),
                turns: 9,
                turns_without_tokens: 1,
                turns_without_cost: 2,
                turn_time_ms: 3_600_000,
                tool_calls: 120,
                failed_tool_calls: 7,
            },
        }),
        EventBody::MentionsRead(MentionsRead {
            item: item.into(),
            up_to: comment,
        }),
        EventBody::InviteCreated(signed_by(
            &principal,
            workforce,
            InviteCreated {
                kind: InviteKind::Member {
                    handle: Handle::new("grace").unwrap(),
                },
                invite: invite.key(),
                expires_ms: 5_000,
            },
        )),
        EventBody::MemberJoined(MemberJoined {
            invite: EventId::of(b"invite"),
            proof: invite
                .prove(workforce, EventId::of(b"invite"), device.key())
                .unwrap(),
            accepted: signed_by(
                &PrincipalSigner::from_bytes(&[4; 32]).unwrap(),
                workforce,
                MemberAccepted {
                    invite: EventId::of(b"invite"),
                    device: device.key(),
                },
            ),
        }),
        EventBody::SessionTime(SessionTime {
            session,
            tool_time: crate::usage::ToolTime {
                counting: 2,
                total_ms: 2_700_000,
                by_kind: BTreeMap::from([
                    (crate::usage::ToolKind::Read, 60_000),
                    (crate::usage::ToolKind::Execute, 2_640_000),
                    (crate::usage::ToolKind::Other, 1),
                ]),
                by_command: BTreeMap::from([
                    ("cargo test".into(), 2_000_000),
                    ("wf work submit".into(), 1_000),
                ]),
            },
        }),
        EventBody::CheckRun(CheckRun {
            task: item,
            stage: CheckStage::Submission { session },
            waited_ms: 30_000,
            checks: vec![
                CheckTime {
                    name: CommandName::new("fmt").unwrap(),
                    outcome: CheckOutcome::Skipped,
                },
                CheckTime {
                    name: CommandName::new("clippy").unwrap(),
                    outcome: CheckOutcome::Passed { ms: 95_000 },
                },
                CheckTime {
                    name: CommandName::new("test").unwrap(),
                    outcome: CheckOutcome::Failed {
                        ms: 600_000,
                        target_ms: Some(590_000),
                    },
                },
                CheckTime {
                    name: CommandName::new("examples").unwrap(),
                    outcome: CheckOutcome::TimedOut { ms: 1_200_000 },
                },
            ],
        }),
        EventBody::CheckRun(CheckRun {
            task: item,
            stage: CheckStage::Merge,
            waited_ms: 0,
            checks: vec![CheckTime {
                name: CommandName::new("test").unwrap(),
                outcome: CheckOutcome::Failed {
                    ms: 1,
                    target_ms: None,
                },
            }],
        }),
        EventBody::HoldPlaced(HoldPlaced {
            scope: HoldScope::Workforce,
            note: Some("the release is cut".to_string()),
        }),
        EventBody::HoldPlaced(HoldPlaced {
            scope: HoldScope::Device(device.key()),
            note: None,
        }),
        EventBody::HoldLifted(HoldLifted {
            hold: EventId::of(b"hold"),
        }),
        EventBody::DraftRead(DraftRead { item: item.into() }),
        EventBody::DeviceRemoved(signed_by(
            &principal,
            workforce,
            DeviceRemoved {
                device: DeviceSigner::from_bytes(&[3; 32]).unwrap().key(),
                written_by: device.key(),
            },
        )),
        EventBody::OwnerAdded(signed_by(
            &principal,
            workforce,
            OwnerAdded {
                principal: PrincipalSigner::from_bytes(&[4; 32]).unwrap().key(),
                hlc: Hlc::next_after(Hlc::ZERO, 1_000).unwrap(),
            },
        )),
        EventBody::OwnerRemoved(signed_by(
            &principal,
            workforce,
            OwnerRemoved {
                principal: PrincipalSigner::from_bytes(&[4; 32]).unwrap().key(),
                hlc: Hlc::next_after(Hlc::ZERO, 1_000).unwrap(),
                written_by: device.key(),
            },
        )),
        EventBody::MemberRemoved(signed_by(
            &principal,
            workforce,
            MemberRemoved {
                principal: PrincipalSigner::from_bytes(&[4; 32]).unwrap().key(),
                written_by: device.key(),
            },
        )),
        EventBody::InviteCreated(signed_by(
            &principal,
            workforce,
            InviteCreated {
                kind: InviteKind::Replacement {
                    principal: PrincipalSigner::from_bytes(&[4; 32]).unwrap().key(),
                },
                invite: invite.key(),
                expires_ms: 5_000,
            },
        )),
        EventBody::BundleCreated(BundleCreated {
            title: "Several principals".into(),
            body: "The goal".into(),
            priority: Some(Priority::P1),
            target: Some(BranchName::new("release/2.0").unwrap()),
            state: BundleState::Draft,
        }),
        EventBody::BundleEdited(BundleEdited {
            bundle,
            changes: vec![
                BundleChange::Title("new".into()),
                BundleChange::Body("plan".into()),
                BundleChange::Priority(None),
                BundleChange::Target(Some(BranchName::new("release/2.0").unwrap())),
                BundleChange::Target(None),
            ],
        }),
        EventBody::BundleMoved(BundleMoved {
            bundle,
            to: BundleState::Cancelled,
            because: Some(comment),
        }),
        EventBody::TaskEdited(TaskEdited {
            task: item,
            changes: vec![
                Change::Bundle(Some(bundle)),
                Change::Bundle(None),
                Change::Target(Some(BranchName::new("release/2.0").unwrap())),
                Change::Target(None),
            ],
        }),
    ]
}

/// Prints the lines for `golden_bodies.txt` as the current version writes them.
#[test]
#[ignore = "prints; run by hand for a new event version"]
fn print_golden_bodies() {
    let principal = PrincipalSigner::from_bytes(&[1; 32]).unwrap();
    let device = DeviceSigner::from_bytes(&[2; 32]).unwrap();
    for body in bodies() {
        let event = EventBuilder::genesis(device.key(), Actor::Principal(principal.key()), 1_000)
            .sign(&device, body)
            .unwrap();
        println!(
            "{} {}",
            body_tag(&event),
            data_encoding::HEXLOWER.encode(&event.encode().unwrap())
        );
    }
}
