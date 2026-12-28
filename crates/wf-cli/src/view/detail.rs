//! One item in full, as `wf task show` shows it: its body, links, comments and activity.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Serialize;
use wf_core::activity::{Activity, Entry};
use wf_core::body::{Body, BodyPart, StepId};
use wf_core::crdt::SetChange;
use wf_core::event::{BundleChange, Change, CommentKind, Event};
use wf_core::graph::{DependencyGraph, Readiness};
use wf_core::id::{CommentId, HashId, ItemId};
use wf_core::identity::{Actor, DeviceKey};
use wf_core::inbox::{InboxEntry, InboxKind, PrincipalReviewReason, Waiting, round_count};
use wf_core::item::{BundleState, Item, Task, TaskEntry, TaskState, WrittenIn};
use wf_core::lifecycle::Rounds;
use wf_core::policy::{BranchName, ReviewStep};
use wf_core::refs::{self, Token};
use wf_core::resolve::MentionTarget;
use wf_core::review::{ReviewStatus, step_names};
use wf_core::session::{CommitId, EndReason, SessionRole, Verdict};
use wf_core::shown::ShownState;
use wf_core::state::State;
use wf_core::stats::TaskStats;
use wf_core::supervision::WaitsOn;
use wf_core::usage::Usage;

use super::item::{TaskSummary, summary};
use super::session::session_label;
use super::status::{staffing_advice, unstaffed_steps};
use super::{ActorKind, ActorView, actor_view, mention_view, set_change, timestamp};

#[derive(Serialize)]
pub struct LinkView {
    pub id: ItemId,
    pub title: String,
    pub state: ItemStateView,
    /// A concurrent link formed a cycle and this edge was dropped.
    pub ignored: bool,
}

/// The state of a task or of a bundle, by its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ItemStateView {
    Task(ShownState),
    Bundle(BundleState),
}

fn link_view(state: &State, id: impl Into<ItemId>, ignored: bool) -> LinkView {
    let id = id.into();
    let (title, item_state) = match (state.task_id(id), state.bundle_id(id)) {
        (Some(task), _) => {
            let view = state.task(task).expect("linked items exist");
            let shown = state.shown_state(task).expect("linked items exist");
            (view.title().to_string(), ItemStateView::Task(shown))
        }
        (None, Some(bundle)) => {
            let bundle = state.bundle(bundle).expect("linked items exist");
            (
                bundle.title().to_string(),
                ItemStateView::Bundle(bundle.state()),
            )
        }
        (None, None) => unreachable!("linked items exist"),
    };
    LinkView {
        id,
        title,
        state: item_state,
        ignored,
    }
}

/// An item, or a comment on it, that this item refers to.
#[derive(Serialize)]
pub struct ReferenceView {
    #[serde(flatten)]
    pub item: LinkView,
    /// The short id of the comment referenced, when the reference is to a comment.
    pub comment: Option<String>,
}

/// An item that references this one, or a comment on it; once, however often it does so.
#[derive(Serialize)]
pub struct BacklinkView {
    pub item: ItemId,
    pub title: String,
    /// The short id of the comment of this item referenced, when it is one.
    pub comment: Option<String>,
}

/// One [`BacklinkView`] per referencing item and comment of this item referenced.
pub(super) fn backlink_views(state: &State, target: ItemId) -> Vec<BacklinkView> {
    let mut views = BTreeMap::new();
    for backlink in state.backlinks(target) {
        views
            .entry((backlink.from.item, backlink.comment))
            .or_insert_with(|| BacklinkView {
                item: backlink.from.item,
                title: state
                    .item(backlink.from.item)
                    .map(|item| item.title().to_string())
                    .unwrap_or_default(),
                comment: backlink.comment.map(|comment| comment.short()),
            });
    }
    views.into_values().collect()
}

#[derive(Serialize)]
pub struct SourceView {
    pub item: ItemId,
    pub title: String,
    /// The comment or move note the reference is in, by id; `None` for the body.
    pub in_comment: Option<String>,
}

pub fn source_view(state: &State, source: &wf_core::resolve::Source) -> SourceView {
    SourceView {
        item: source.item,
        title: state
            .item(source.item)
            .map(|item| item.title().to_string())
            .unwrap_or_default(),
        in_comment: match source.written_in {
            WrittenIn::Body => None,
            WrittenIn::Comment(id) => Some(id.to_string()),
        },
    }
}

#[derive(Serialize)]
pub struct CommentView {
    pub id: String,
    /// The short id the comment is resolved and referenced by within its item.
    pub short: String,
    pub kind: CommentKindView,
    pub by: ActorView,
    pub at: Timestamp,
    /// The session that wrote it, such as `coder work 7c2k`, when an agent did.
    pub session: Option<String>,
    /// The step it is about.
    pub step: Option<StepRefView>,
    /// The short ids of the blockers and change requests this comment resolves.
    pub resolves: Vec<String>,
    /// Blockers and change requests only: the short id of the comment that resolved it.
    pub resolved_by: Option<String>,
}

/// What a comment is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentKindView {
    Comment,
    Blocker,
    ChangeRequest,
    CommitMessage,
}

impl From<CommentKind> for CommentKindView {
    fn from(kind: CommentKind) -> Self {
        match kind {
            CommentKind::Plain => CommentKindView::Comment,
            CommentKind::Blocker => CommentKindView::Blocker,
            CommentKind::ChangeRequest | CommentKind::CheckFailure => {
                CommentKindView::ChangeRequest
            }
            CommentKind::CommitMessage => CommentKindView::CommitMessage,
        }
    }
}

/// What kind of thing happened to an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Created,
    Comment,
    Moved,
    Edited,
    /// A body edit lost to a concurrent one.
    BodyOverwritten,
    DependsOn,
    Archived,
    Unarchived,
    SessionStarted,
    SessionEnded,
    Reviewed,
    Merged,
    /// A dependency of the item was done or cancelled.
    DependencyFinished,
    /// Another item now depends, or no longer depends, on this one.
    Dependent,
    ReferencedIn,
    /// An event about the workforce rather than an item, such as a new agent or device; the
    /// summary says what.
    Workforce,
}

/// One thing that happened to an item.
#[derive(Serialize)]
pub struct ActivityView {
    pub at: Timestamp,
    pub by: ActorView,
    pub kind: ActivityKind,
    /// What happened, in a few words: `moved to done`, `#k3f9ab now depends on this`.
    pub summary: String,
    /// The comment, for a comment, or the comment that says why for a move or a verdict.
    pub comment: Option<CommentView>,
    /// The text that goes with what happened, shown below it: what a comment says, the step that
    /// was checked or unchecked, or what an overwritten body edit said, so it is not lost silently.
    pub text: Option<String>,
    /// For the end of a session, what it used, once its daemon counted it.
    pub usage: Option<Usage>,
}

/// A blocker or change request nothing has resolved yet.
#[derive(Serialize)]
pub struct OpenCommentView {
    pub id: String,
    pub kind: CommentKindView,
    pub by: ActorView,
}

#[derive(Serialize)]
pub struct StepRefView {
    /// `None` when the step was edited since: the report then points at nothing.
    pub number: Option<usize>,
    pub text: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BodyPartView {
    Markdown {
        text: String,
    },
    Step {
        /// What `wf task check` takes.
        number: usize,
        done: bool,
        text: String,
    },
}

pub fn body_parts(body: &Body) -> Vec<BodyPartView> {
    let mut number = 0;
    body.parts()
        .iter()
        .map(|part| match part {
            BodyPart::Markdown(text) => BodyPartView::Markdown { text: text.clone() },
            BodyPart::Step { text, done, .. } => {
                number += 1;
                BodyPartView::Step {
                    number,
                    done: *done,
                    text: text.clone(),
                }
            }
        })
        .collect()
}

#[derive(Serialize)]
pub struct TaskDetail {
    #[serde(flatten)]
    pub summary: TaskSummary,
    pub body: Vec<BodyPartView>,
    pub author: ActorView,
    pub created: Timestamp,
    pub updated: Timestamp,
    /// The review level the item needs: its own, or the policy's for tasks.
    pub review: String,
    /// Where the review of the submitted work stands.
    pub review_status: Option<ReviewStatusView>,
    /// The rounds of changes requested by agent reviews since the principal last acted on the
    /// item, when its review level limits them.
    pub review_rounds: Option<ReviewRoundsView>,
    /// Where the approved work is on its way to the target branch, while it is in the merge of
    /// the daemon; set by whoever asked the daemon ([`TaskDetail::set_merging`]).
    pub merging: Option<super::MergingView>,
    /// What happens when a session ends without finishing: its own level, or the policy's for
    /// tasks.
    pub recovery: String,
    /// How many rounds the work went through, and how long it took.
    pub stats: TaskStats,
    /// What about the item waits on the principal, as `wf inbox` lists it, in full.
    pub waiting: Vec<WaitingView>,
    pub requires: Vec<String>,
    pub depends_on: Vec<LinkView>,
    pub required_by: Vec<LinkView>,
    pub references: Vec<ReferenceView>,
    pub referenced_by: Vec<BacklinkView>,
    pub mentions: Vec<ActorView>,
    /// Everything that happened to the item, oldest first.
    pub activity: Vec<ActivityView>,
    pub open: Vec<OpenCommentView>,
    pub flags: Vec<String>,
}

/// How many review rounds an item had, of how many its review level allows.
#[derive(Serialize)]
pub struct ReviewRoundsView {
    pub rounds: u32,
    pub max_rounds: u32,
}

/// Something about the item that waits on the principal, with what was written about it, so
/// nothing has to be looked up. The kind is said once, in the heading.
#[derive(Serialize)]
pub struct WaitingView {
    pub kind: InboxKind,
    /// A few words that head it: `blocker fn6y`, `review of 3f9a2c1`, `2 sessions failed`.
    pub heading: String,
    /// Who wrote the blocker or the mention, or drafted the item.
    pub from: Option<ActorView>,
    /// Whom a blocker waits on.
    pub waits_on: Option<ActorView>,
    /// Of sessions that failed, the last.
    pub last_session: Option<LastSessionView>,
    /// What the principal does about it, in markdown.
    pub to_do: String,
    /// What was written about it: the text of the blocker or the mention, the last comment of the
    /// session that failed, or the change requests the principal decides over.
    pub written: Vec<WrittenView>,
}

/// The last of the sessions that failed on an item.
#[derive(Serialize)]
pub struct LastSessionView {
    pub session: ActorView,
    /// How it ended: `released`, `timed out`.
    pub ended: String,
}

/// A comment that a notice shows in full.
#[derive(Serialize)]
pub struct WrittenView {
    pub comment: String,
    pub kind: CommentKindView,
    pub by: ActorView,
    /// Its markdown.
    pub text: String,
    /// Whom the text mentions.
    pub mentions: Vec<WrittenMentionView>,
}

/// A mention in a text that names someone the workforce knows.
#[derive(Serialize)]
pub struct WrittenMentionView {
    /// As the text has it: `@coder`, `@ada/coder`.
    pub written: String,
    pub kind: ActorKind,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReviewStatusView {
    Awaiting {
        /// What each step that still waits is, as they run at once: `principal`, or
        /// `agent: review, strong-model`, with the name of the step before the colon when it has
        /// one, as in `agent security: review, strong-model`.
        steps: Vec<String>,
        /// The names of those steps, `unnamed` for an agent step without one.
        open: Vec<String>,
        /// The names of the steps of that entry that approved already, `unnamed` for a step
        /// without one. Empty for an entry of one step.
        approved: Vec<String>,
    },
    ChangesRequested,
    /// An agent's review requested changes after `rounds` rounds of them, the round limit of the
    /// review level: the principal decides.
    RoundLimitReached {
        rounds: u32,
    },
    Approved {
        /// `None` for work submitted without commits.
        commit: Option<String>,
    },
    Merged {
        commit: String,
    },
}

/// `None` for work that needs no review: there is no review to tell about.
fn review_status_view(status: ReviewStatus) -> Option<ReviewStatusView> {
    Some(match status {
        ReviewStatus::NotNeeded { .. } => return None,
        ReviewStatus::Awaiting { steps, approved } => ReviewStatusView::Awaiting {
            open: steps
                .iter()
                .map(|step| match step {
                    ReviewStep::Principal => "principal".to_string(),
                    ReviewStep::Agent { name, .. } => step_names(std::slice::from_ref(name)),
                })
                .collect(),
            approved: approved
                .iter()
                .map(|step| step_names(std::slice::from_ref(step)))
                .collect(),
            steps: steps
                .into_iter()
                .map(|step| match step {
                    ReviewStep::Principal => "principal".to_string(),
                    ReviewStep::Agent { name, requires, .. } => format!(
                        "agent{}: {}",
                        name.map_or_else(String::new, |name| format!(" {name}")),
                        requires
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                })
                .collect(),
        },
        ReviewStatus::ChangesRequested => ReviewStatusView::ChangesRequested,
        ReviewStatus::RoundLimitReached { rounds } => {
            ReviewStatusView::RoundLimitReached { rounds }
        }
        ReviewStatus::Approved { commit } => ReviewStatusView::Approved {
            commit: commit.map(|commit| commit.to_string()),
        },
        ReviewStatus::Merged { commit } => ReviewStatusView::Merged {
            commit: commit.to_string(),
        },
    })
}

/// The activity of `item`, whose body with its ticks is `body`.
pub(super) fn activity_views(
    state: &State,
    own: DeviceKey,
    item: &Item,
    body: &Body,
    entries: &[Entry],
) -> Vec<ActivityView> {
    let short_commit = |commit: &CommitId| commit.short();
    let mut views: Vec<ActivityView> = Vec::new();
    for entry in entries {
        let by = actor_view(state, &entry.by);
        let at = timestamp(entry.at);
        let (kind, summary) = match &entry.activity {
            Activity::Created => (
                ActivityKind::Created,
                match state.bundle_id(item.id()) {
                    Some(_) => "created the bundle",
                    None => "created the task",
                }
                .to_string(),
            ),
            Activity::Commented {
                comment,
                kind,
                text,
                resolves,
                step,
            } => {
                let view = CommentView {
                    id: comment.to_string(),
                    short: comment.short(),
                    kind: CommentKindView::from(*kind),
                    by: by.clone(),
                    at,
                    session: item
                        .comments()
                        .get(comment)
                        .and_then(|folded| folded.session())
                        .and_then(|session| state.session(session))
                        .map(|session| session_label(state, own, session)),
                    step: step.map(|step| step_ref(body, step)),
                    resolves: resolves.iter().map(HashId::short).collect(),
                    resolved_by: item
                        .comments()
                        .get(comment)
                        .and_then(|folded| folded.resolved())
                        .map(|resolved| resolved.by.short()),
                };
                views.push(ActivityView {
                    at,
                    by,
                    kind: ActivityKind::Comment,
                    summary: kind.label(),
                    comment: Some(view),
                    text: Some(text.clone()),
                    usage: None,
                });
                continue;
            }
            Activity::Moved { to, because } => {
                let mut view = ActivityView {
                    at,
                    by,
                    kind: ActivityKind::Moved,
                    summary: format!("moved to {to}"),
                    comment: None,
                    text: None,
                    usage: None,
                };
                attach_reason(&mut views, &mut view, *because);
                views.push(view);
                continue;
            }
            Activity::BundleMoved { to, because } => {
                let mut view = ActivityView {
                    at,
                    by,
                    kind: ActivityKind::Moved,
                    summary: format!("moved to {to}"),
                    comment: None,
                    text: None,
                    usage: None,
                };
                attach_reason(&mut views, &mut view, *because);
                views.push(view);
                continue;
            }
            Activity::BundleEdited(change) => (
                ActivityKind::Edited,
                match change {
                    BundleChange::Title(title) => format!("renamed it to \"{title}\""),
                    BundleChange::Body(_) => "edited the body".to_string(),
                    BundleChange::Priority(Some(priority)) => format!("set priority {priority}"),
                    BundleChange::Priority(None) => "cleared the priority".to_string(),
                    BundleChange::Target(Some(target)) => format!("target → {target}"),
                    BundleChange::Target(None) => "target → the policy's".to_string(),
                },
            ),
            Activity::Reviewed {
                commit,
                verdict,
                because,
            } => {
                let on = commit
                    .as_ref()
                    .map_or_else(|| "the work without commits".to_string(), short_commit);
                let summary = match verdict {
                    Verdict::Approve => format!("approved {on}"),
                    Verdict::RequestChanges => format!("requested changes on {on}"),
                    Verdict::Escalate => format!("escalated {on} to the principal"),
                };
                let mut view = ActivityView {
                    at,
                    by,
                    kind: ActivityKind::Reviewed,
                    summary,
                    comment: None,
                    text: None,
                    usage: None,
                };
                attach_reason(&mut views, &mut view, *because);
                views.push(view);
                continue;
            }
            Activity::Edited(change) => {
                let (summary, text) = edit_summary(body, change);
                views.push(ActivityView {
                    at,
                    by,
                    kind: ActivityKind::Edited,
                    summary,
                    comment: None,
                    text,
                    usage: None,
                });
                continue;
            }
            Activity::BodyOverwritten { body: lost } => {
                views.push(ActivityView {
                    at,
                    by,
                    kind: ActivityKind::BodyOverwritten,
                    summary: "edited the body, overwritten by a concurrent edit".into(),
                    comment: None,
                    text: Some(lost.clone()),
                    usage: None,
                });
                continue;
            }
            Activity::DependsOn(SetChange::Add(target)) => (
                ActivityKind::DependsOn,
                format!("now depends on {}", item_label(target)),
            ),
            Activity::DependsOn(SetChange::Remove { value, .. }) => (
                ActivityKind::DependsOn,
                format!("no longer depends on {}", item_label(value)),
            ),
            Activity::Archived => (ActivityKind::Archived, "archived".to_string()),
            Activity::Unarchived => (ActivityKind::Unarchived, "unarchived".to_string()),
            Activity::SessionStarted { role, .. } => (
                ActivityKind::SessionStarted,
                match role {
                    SessionRole::Work => "started work".to_string(),
                    SessionRole::Review {
                        commit: Some(commit),
                        ..
                    } => {
                        format!("started a review of {}", short_commit(commit))
                    }
                    SessionRole::Review { commit: None, .. } => "started a review".to_string(),
                    SessionRole::Supervise => "started supervising".to_string(),
                    SessionRole::Diagnose => "started looking into what went wrong".to_string(),
                },
            ),
            Activity::SessionEnded {
                session,
                reason,
                moved_to,
                because,
                head,
            } => {
                let taken_over_by = state
                    .session(*session)
                    .and_then(|ended| state.taken_over_by(ended))
                    .map(|taker| {
                        format!(
                            "{} on {}",
                            session_label(state, own, taker),
                            state.device_name(taker.device())
                        )
                    });
                let ended = match reason {
                    EndReason::Submitted => match head {
                        Some(commit) => format!("submitted {}", short_commit(commit)),
                        None => "submitted without commits".into(),
                    },
                    EndReason::Reviewed => "finished the review".into(),
                    EndReason::Supervised => "finished supervising".into(),
                    EndReason::Released => "released the task".into(),
                    EndReason::TimedOut => "timed out".into(),
                    EndReason::Failed => "failed".into(),
                    EndReason::Cancelled => "was stopped".into(),
                    EndReason::Interrupted => "was interrupted".into(),
                    EndReason::Diagnosed => "said what went wrong".into(),
                    EndReason::MachineFault(fault) => {
                        format!("was ended by the machine: {}", fault.label())
                    }
                    EndReason::LeaseExpired => match taken_over_by {
                        Some(taker) => format!("was taken over by {taker}: its device was gone"),
                        None => "was taken over: its device was gone".into(),
                    },
                    EndReason::Outclaimed => match taken_over_by {
                        Some(holder) => format!("lost its claim to {holder}, which claimed first"),
                        None => "lost its claim to an earlier session".into(),
                    },
                    EndReason::DeviceRemoved => "ended: its device was removed".into(),
                };
                let summary = match moved_to {
                    Some(to) => format!("{ended} → {to}"),
                    None => ended,
                };
                let mut view = ActivityView {
                    at,
                    by,
                    kind: ActivityKind::SessionEnded,
                    summary,
                    comment: None,
                    text: None,
                    usage: state
                        .session(*session)
                        .and_then(|ended| ended.usage())
                        .cloned(),
                };
                attach_reason(&mut views, &mut view, *because);
                views.push(view);
                continue;
            }
            Activity::Merged { commit } => (
                ActivityKind::Merged,
                format!("merged as {}", short_commit(commit)),
            ),
            Activity::DependencyFinished { item, to } => (
                ActivityKind::DependencyFinished,
                match to {
                    TaskState::Cancelled => {
                        format!("{} {to} · this task is stranded", item_label(item))
                    }
                    TaskState::Draft
                    | TaskState::Open
                    | TaskState::Active
                    | TaskState::Review
                    | TaskState::Done => format!("{} {to}", item_label(item)),
                },
            ),
            Activity::Dependent(SetChange::Add(dependent)) => (
                ActivityKind::Dependent,
                format!("{} now depends on this", item_label(dependent)),
            ),
            Activity::Dependent(SetChange::Remove { value, .. }) => (
                ActivityKind::Dependent,
                format!("{} no longer depends on this", item_label(value)),
            ),
            Activity::ReferencedIn {
                item: other,
                comment,
            } => (
                ActivityKind::ReferencedIn,
                match comment {
                    Some(comment) => {
                        format!("{} referenced in {}", comment.short(), item_label(other))
                    }
                    None => format!("referenced in {}", item_label(other)),
                },
            ),
        };
        views.push(ActivityView {
            at,
            by,
            kind,
            summary,
            comment: None,
            text: None,
            usage: None,
        });
    }
    views
}

/// A move, verdict or end of a session names the comment that says why; written just before, it is
/// shown with it instead of on its own.
fn attach_reason(
    views: &mut Vec<ActivityView>,
    view: &mut ActivityView,
    because: Option<CommentId>,
) {
    let Some(because) = because else {
        return;
    };
    let names_it = views
        .last()
        .and_then(|last| last.comment.as_ref())
        .is_some_and(|comment| {
            comment.short == because.short() && comment.kind == CommentKindView::Comment
        });
    if names_it && let Some(reason) = views.pop() {
        view.comment = reason.comment;
        view.text = reason.text;
    }
}

/// What an edit did, in a few words, and the text that goes with it: the step, for a step that was
/// checked or unchecked.
fn edit_summary(body: &Body, change: &Change) -> (String, Option<String>) {
    let summary = match change {
        Change::Title(title) => format!("renamed it to \"{title}\""),
        Change::Body(_) => "edited the body".to_string(),
        Change::Priority(Some(priority)) => format!("set priority {priority}"),
        Change::Priority(None) => "cleared the priority".to_string(),
        Change::Labels(change) => format!("labels {}", set_change(change)),
        Change::Requires(change) => format!("requires {}", set_change(change)),
        Change::ReviewLevel(Some(level)) => format!("review → {level}"),
        Change::ReviewLevel(None) => "review → the policy's level for tasks".to_string(),
        Change::RecoveryLevel(Some(level)) => format!("recovery → {level}"),
        Change::RecoveryLevel(None) => "recovery → the policy's level for tasks".to_string(),
        Change::Bundle(Some(bundle)) => format!("put it in bundle {}", item_label(bundle)),
        Change::Bundle(None) => "took it out of its bundle".to_string(),
        Change::Target(Some(target)) => format!("target → {target}"),
        Change::Target(None) => "target → its bundle's or the policy's".to_string(),
        Change::StepDone { step, done } => {
            let verb = if *done { "checked" } else { "unchecked" };
            return match step_ref(body, *step) {
                StepRefView {
                    number: Some(number),
                    text,
                } => (format!("{verb} step {number}"), text),
                StepRefView { .. } => (format!("{verb} a step since edited"), None),
            };
        }
    };
    (summary, None)
}

pub(crate) fn step_ref(body: &Body, step: StepId) -> StepRefView {
    match body.step(step) {
        Some(found) => StepRefView {
            number: Some(found.number),
            text: Some(found.text.to_string()),
        },
        None => StepRefView {
            number: None,
            text: None,
        },
    }
}

impl TaskDetail {
    /// Sets where the approved work is on its way to the target branch, as the daemon says; a
    /// pull request that waits for the principal at the origin also waits in [`Self::waiting`].
    pub fn set_merging(&mut self, merging: Option<super::MergingView>) {
        if let Some(super::MergingView::AtOrigin(pull_request)) = &merging
            && pull_request.waits_on_you
        {
            self.waiting.push(at_origin_waiting(pull_request));
        }
        self.merging = merging;
    }
}

impl TaskDetail {
    /// Sets what keeps the approved work of the item from merging on this device, if anything,
    /// from what the daemon says is wrong with the machine and is in the merge.
    pub fn set_cannot_merge(
        &mut self,
        state: &State,
        faults: &wf_daemon::MachineFaults,
        merges: &[wf_daemon::MergeProgress],
    ) {
        self.summary.set_cannot_merge(faults);
        let id = self.summary.id;
        self.waiting.extend(
            faults
                .cannot_merge
                .iter()
                .filter(|failed| failed.item == id)
                .map(|failed| {
                    let target = state
                        .target_of_id(id)
                        .map_or("its target", BranchName::as_str);
                    WaitingView {
                        kind: InboxKind::CannotMerge,
                        heading: format!("cannot merge {} into {target}", failed.commit.short()),
                        from: None,
                        waits_on: None,
                        last_session: None,
                        to_do: wf_daemon::cannot_merge_to_do(failed, merges),
                        written: Vec::new(),
                    }
                }),
        );
    }
}

/// What a pull request that waits for the principal at the origin says in the item's notices.
fn at_origin_waiting(pull_request: &super::PullRequestView) -> WaitingView {
    WaitingView {
        kind: InboxKind::AtOrigin,
        heading: pull_request.heading(),
        from: None,
        waits_on: None,
        last_session: None,
        to_do: pull_request.what_to_do(),
        written: Vec::new(),
    }
}

/// The mentions in `text` that name someone, each as it is written there.
fn written_mentions(state: &State, text: &str) -> Vec<WrittenMentionView> {
    refs::parse(text)
        .into_iter()
        .filter_map(|token| match token {
            Token::Mention(mention) => Some(WrittenMentionView {
                kind: mention_view(state, &state.mention(&mention)?).kind,
                written: mention.to_string(),
            }),
            Token::ItemRef(_) | Token::CommentRef { .. } => None,
        })
        .collect()
}

/// What about `item` waits on the principal, each with what was written about it, taken from the
/// `inbox` of the state and the item's activity `entries`.
fn waiting_views(
    state: &State,
    inbox: &[InboxEntry],
    item: &Task,
    entries: &[Entry],
) -> Vec<WaitingView> {
    let comments = item.item().comments();
    let written: Vec<(&Entry, CommentId, CommentKind, &str)> = entries
        .iter()
        .filter_map(|entry| {
            let Activity::Commented {
                comment,
                kind,
                text,
                ..
            } = &entry.activity
            else {
                return None;
            };
            Some((entry, *comment, *kind, text.trim_end()))
        })
        .collect();
    let view =
        |&(entry, comment, kind, text): &(&Entry, CommentId, CommentKind, &str)| WrittenView {
            comment: comment.short(),
            kind: kind.into(),
            by: actor_view(state, &entry.by),
            text: text.to_owned(),
            mentions: written_mentions(state, text),
        };
    let by = |comment| {
        comments
            .get(&comment)
            .map(|found| actor_view(state, &found.by))
    };
    let text_of = |comment| -> Vec<WrittenView> {
        written
            .iter()
            .filter(|(_, id, _, _)| *id == comment)
            .map(view)
            .collect()
    };
    inbox
        .iter()
        .filter(|entry| entry.item == item.id())
        .map(|entry| {
            let waiting = WaitingView {
                kind: entry.waiting.kind(),
                heading: String::new(),
                from: None,
                waits_on: None,
                last_session: None,
                to_do: state.what_to_do(entry),
                written: Vec::new(),
            };
            match entry.waiting {
                Waiting::Blocker { comment } => WaitingView {
                    heading: format!("blocker {}", comment.short()),
                    from: by(comment),
                    waits_on: state
                        .standing_blockers_of(item)
                        .into_iter()
                        .find(|blocker| blocker.comment == comment)
                        .and_then(|blocker| match blocker.waits_on {
                            WaitsOn::Principal(key) => {
                                Some(actor_view(state, &Actor::Principal(key)))
                            }
                            WaitsOn::Agent(agent) => {
                                Some(mention_view(state, &MentionTarget::Agent(agent)))
                            }
                            WaitsOn::Owners => Some(ActorView {
                                kind: ActorKind::Principal,
                                label: "the owners".to_string(),
                            }),
                            // Not in the inbox of a principal, and no one to name.
                            WaitsOn::Supervisor => None,
                        }),
                    written: text_of(comment),
                    ..waiting
                },
                Waiting::Draft => WaitingView {
                    heading: "draft".to_string(),
                    from: Some(actor_view(state, item.author())),
                    ..waiting
                },
                Waiting::Mention { comment } => WaitingView {
                    heading: format!("mention {}", comment.short()),
                    from: by(comment),
                    written: text_of(comment),
                    ..waiting
                },
                Waiting::PrincipalReview {
                    reason: PrincipalReviewReason::Step,
                    commit,
                    ..
                } => WaitingView {
                    heading: match commit {
                        Some(commit) => format!("review of {}", commit.short()),
                        None => "review of work without commits".to_string(),
                    },
                    ..waiting
                },
                Waiting::PrincipalReview {
                    reason: PrincipalReviewReason::RoundLimit { rounds },
                    ..
                } => WaitingView {
                    heading: format!("round limit reached after {}", round_count(rounds)),
                    // The change requests the principal decides over.
                    written: written
                        .iter()
                        .filter(|(_, id, _, _)| {
                            comments.get(id).is_some_and(|comment| {
                                comment.kind.is_change_request() && comment.is_open()
                            })
                        })
                        .map(view)
                        .collect(),
                    ..waiting
                },
                Waiting::Recovery {
                    ref role,
                    failures,
                    last,
                } => {
                    let sessions = match role {
                        SessionRole::Work => "session",
                        SessionRole::Review { .. } => "review session",
                        SessionRole::Supervise => "supervise session",
                        SessionRole::Diagnose => "diagnose session",
                    };
                    WaitingView {
                        heading: match failures {
                            1 => format!("a {sessions} failed"),
                            failures => format!("{failures} {sessions}s failed"),
                        },
                        last_session: state.session(last).map(|session| LastSessionView {
                            session: mention_view(state, &MentionTarget::Session(last)),
                            ended: session
                                .ended()
                                .map_or_else(|| "ended".to_string(), |ended| ended.reason.label()),
                        }),
                        written: written
                            .iter()
                            .rev()
                            .find(|(entry, ..)| {
                                matches!(entry.by, Actor::Agent { session, .. } if session == last)
                            })
                            .map(view)
                            .into_iter()
                            .collect(),
                        ..waiting
                    }
                }
            }
        })
        .collect()
}

/// The detail of an item, archived or not, as the device `own` shows it. `inbox` is [`State::inbox`], `events` the log, for the item's
/// activity.
pub fn task_detail(
    state: &State,
    own: DeviceKey,
    graph: &DependencyGraph,
    inbox: &[InboxEntry],
    item: &Task,
    events: &[Event],
    now_ms: u64,
) -> TaskDetail {
    let policy = &state.policy().expect("a workforce has a policy").policy;
    let mut flags = Vec::new();
    if item.priority().is_none() && item.item().archived_at().is_none() {
        flags.push("it needs a priority; set one with `wf task edit --priority`".to_string());
    }
    let mut depends_on = Vec::new();
    for target in item.depends_on().values() {
        let ignored = graph.is_ignored(item.id(), *target);
        if ignored {
            flags.push(format!(
                "dependency on #{} was ignored: concurrent links formed a cycle",
                target.short()
            ));
        }
        depends_on.push(link_view(state, *target, ignored));
    }
    let required_by = graph
        .dependents(item.id())
        .map(|id| link_view(state, id, false))
        .collect();
    if state.readiness(graph, item) == Some(Readiness::Stranded) {
        flags.push(
            "stranded: a dependency was cancelled; `wf task link --remove-depends-on` frees it"
                .to_string(),
        );
    }
    if let Some(readiness) = state.readiness(graph, item)
        && let Some(unmet) = state.unmet_requirements(item)
    {
        let unstaffed = match readiness {
            Readiness::Unstaffed => "unstaffed: ",
            Readiness::Ready
            | Readiness::Claimed
            | Readiness::Blocked
            | Readiness::Held(_)
            | Readiness::Stranded => "",
        };
        flags.push(format!(
            "{unstaffed}{unmet}; {}",
            staffing_advice(item.id())
        ));
    }
    if let Some((_, steps)) = state
        .unstaffed_reviews()
        .into_iter()
        .find(|(unstaffed, _)| *unstaffed == item.id())
    {
        flags.push(format!(
            "the review waits for {} that no agent started on this workforce can take",
            unstaffed_steps(&steps)
        ));
    }

    let entries = state.activity(item.id().into(), events);
    let activity = activity_views(state, own, item.item(), &item.body(), &entries);
    let open = item
        .item()
        .open_comments()
        .into_iter()
        .map(|(id, comment)| OpenCommentView {
            id: id.short(),
            kind: CommentKindView::from(comment.kind),
            by: actor_view(state, &comment.by),
        })
        .collect();

    TaskDetail {
        summary: summary(state, graph, TaskEntry::of(item)),
        body: body_parts(&item.body()),
        author: actor_view(state, item.author()),
        created: timestamp(item.created()),
        updated: timestamp(item.updated()),
        stats: state
            .task_stats(item.id(), now_ms)
            .expect("a task of the state has stats"),
        review: item.effective_review_level(policy).to_string(),
        review_status: state.review_status(item.id()).and_then(review_status_view),
        review_rounds: policy
            .review_level(item.effective_review_level(policy))
            .and_then(|level| level.max_rounds)
            .map(|max_rounds| ReviewRoundsView {
                rounds: state.review_rounds(item.id(), Rounds::All),
                max_rounds: max_rounds.get(),
            }),
        merging: None,
        recovery: item.effective_recovery_level(policy).to_string(),
        waiting: waiting_views(state, inbox, item, &entries),
        requires: item.requires().values().map(ToString::to_string).collect(),
        depends_on,
        required_by,
        references: state
            .references_from(item.item())
            .into_iter()
            .map(|reference| ReferenceView {
                item: link_view(state, reference.item(), false),
                comment: reference.comment().map(|comment| comment.short()),
            })
            .collect(),
        referenced_by: backlink_views(state, item.id().into()),
        mentions: state
            .mentions_in(item.item())
            .iter()
            .map(|target| mention_view(state, target))
            .collect(),
        activity,
        open,
        flags,
    }
}

#[derive(Serialize)]
pub struct MentionsView {
    pub target: String,
    pub sources: Vec<SourceView>,
}

/// `#k3f7a2`: an item, a task or a bundle, as text names it.
fn item_label(id: &impl HashId) -> String {
    format!("#{}", id.short())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use wf_core::id::TaskId;

    use wf_core::autonomy::StartMode;
    use wf_core::event::{DeviceProfile, Event, EventBody};
    use wf_core::id::SessionId;
    use wf_core::identity::Actor;
    use wf_core::name::AgentName;
    use wf_core::testing::*;

    use super::*;

    const UNSTAFFED: &str =
        "the review waits for an agent step that no agent started on this workforce can take";

    fn flags(state: &State, own: DeviceKey, item: TaskId) -> Vec<String> {
        let TaskEntry::Live(item) = state.task(item).unwrap() else {
            unreachable!("the task is live")
        };
        let inbox = state.inbox(item.author().principal());
        task_detail(state, own, &state.dependency_graph(), &inbox, item, &[], 0).flags
    }

    #[test]
    fn a_review_no_hosted_agent_can_take_is_flagged_on_the_item() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut now = 2_000;
        let mut apply = |state: &mut State, body| {
            now += 1;
            fixture.apply(state, 0, now, body)
        };
        apply(&mut state, define_agent_with("coder", &[]));
        let EventBody::AgentDefined(mut reviewer) =
            define_agent_with("reviewer", &["review", "strong-model"])
        else {
            unreachable!("`define_agent_with` makes an `AgentDefined`")
        };
        reviewer.autonomy.start = StartMode::Auto;
        apply(&mut state, EventBody::AgentDefined(reviewer));
        let item: TaskId = apply(&mut state, create_reviewed("work", "standard"))
            .id()
            .into();
        let session: SessionId = apply(&mut state, start_session("coder", item)).id().into();
        apply(&mut state, moved(item, TaskState::Review));
        apply(&mut state, end_session(session, EndReason::Submitted));
        assert_eq!(state.unstaffed_reviews(), [(item, Vec::new())]);
        assert!(flags(&state, fixture.devices[0].key(), item).contains(&UNSTAFFED.to_string()));

        apply(
            &mut state,
            EventBody::DeviceProfile(DeviceProfile {
                name: "laptop".into(),
                hardware: String::new(),
                agents: BTreeMap::from([(AgentName::new("reviewer").unwrap(), 1)]),
                max_sessions: 1,
            }),
        );
        assert!(!flags(&state, fixture.devices[0].key(), item).contains(&UNSTAFFED.to_string()));
    }

    #[test]
    fn a_session_of_another_member_is_named_with_its_principal() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        fixture.apply_as_member(&mut state, 2_000, define_agent("coder"));
        let item: TaskId = fixture
            .apply(&mut state, 0, 2_001, create("work"))
            .id()
            .into();
        let session: SessionId = fixture
            .apply_as_member(&mut state, 2_002, start_session("coder", item))
            .id()
            .into();
        let session = state.session(session).unwrap();
        let short = session.id().short();
        assert_eq!(
            session_label(&state, fixture.devices[0].key(), session),
            format!("@grace/coder work {short}")
        );
        assert_eq!(
            session_label(&state, fixture.member_device.key(), session),
            format!("coder work {short}")
        );
    }

    /// A session that lost its claim says to which session, on which device.
    #[test]
    fn a_session_taken_over_or_outclaimed_names_the_session_that_has_its_claim() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        let mut events = Vec::new();
        let mut now = 2_000;
        let mut apply =
            |state: &mut State, events: &mut Vec<Event>, device, actor: Option<Actor>, body| {
                now += 1;
                let event = match actor {
                    Some(actor) => fixture.author_as(state, device, actor, now, body),
                    None => fixture.author(state, device, now, body),
                };
                state
                    .receive(event.clone(), wf_core::state::Trust::Untrusted)
                    .unwrap();
                events.push(event.clone());
                event
            };
        let laptop = |name: &str| {
            EventBody::DeviceProfile(DeviceProfile {
                name: name.into(),
                hardware: String::new(),
                agents: BTreeMap::new(),
                max_sessions: 1,
            })
        };
        apply(&mut state, &mut events, 0, None, laptop("laptop"));
        apply(&mut state, &mut events, 1, None, laptop("vm"));
        apply(&mut state, &mut events, 0, None, define_agent("coder"));
        let item: TaskId = apply(&mut state, &mut events, 0, None, create("work"))
            .id()
            .into();
        let gone: SessionId = apply(
            &mut state,
            &mut events,
            1,
            None,
            start_session("coder", item),
        )
        .id()
        .into();
        let daemon = Some(Actor::Daemon(fixture.founder.key()));
        apply(
            &mut state,
            &mut events,
            0,
            daemon,
            end_session(gone, EndReason::LeaseExpired),
        );
        let summaries = |state: &State, events: &[Event]| {
            let TaskEntry::Live(live) = state.task(item).unwrap() else {
                unreachable!("the task is live")
            };
            task_detail(
                state,
                fixture.devices[0].key(),
                &state.dependency_graph(),
                &state.inbox(fixture.founder.key()),
                live,
                events,
                0,
            )
            .activity
            .into_iter()
            .map(|activity| activity.summary)
            .collect::<Vec<_>>()
        };
        let before = summaries(&state, &events);
        assert!(
            before.contains(&"was taken over: its device was gone".to_string()),
            "{before:?}"
        );
        let takeover: SessionId = apply(
            &mut state,
            &mut events,
            0,
            None,
            start_session("coder", item),
        )
        .id()
        .into();
        let takeover = session_label(
            &state,
            fixture.devices[0].key(),
            state.session(takeover).unwrap(),
        );
        let after = summaries(&state, &events);
        let taken_over = format!("was taken over by {takeover} on laptop: its device was gone");
        assert!(after.contains(&taken_over), "{after:?}");

        // The vm comes back with a session it started meanwhile, which the takeover outclaims.
        let late: SessionId = apply(
            &mut state,
            &mut events,
            1,
            None,
            start_session("coder", item),
        )
        .id()
        .into();
        apply(
            &mut state,
            &mut events,
            1,
            None,
            end_session(late, EndReason::Outclaimed),
        );
        let outclaimed = format!("lost its claim to {takeover} on laptop, which claimed first");
        let after = summaries(&state, &events);
        assert!(after.contains(&outclaimed), "{after:?}");
    }
}
