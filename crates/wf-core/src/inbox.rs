//! What waits on a principal, worked out from the state.

use serde::{Deserialize, Serialize};

use crate::brief::speaker;
use crate::event::{CommentKind, DraftRead, EventBody, MentionsRead};
use crate::id::{CommentId, HashId, ItemId, SessionId, TaskId};
use crate::identity::{Actor, PrincipalKey};
use crate::item::{Bundle, BundleState, Item, TaskState};
use crate::policy::ReviewStep;
use crate::recovery::Recovery;
use crate::refs::Token;
use crate::resolve::{MentionTarget, Resolver};
use crate::review::ReviewStatus;
use crate::session::{CommitId, SessionRole};
use crate::state::State;
use crate::supervision::WaitsOn;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Waiting {
    /// A blocker on the item waits on the principal: resolving it is the answer.
    Blocker { comment: CommentId },
    /// The review of the work waits for the principal: `wf review`. `stale` says when the branch
    /// stopped merging into the target after the review was offered.
    PrincipalReview {
        commit: Option<CommitId>,
        stale: Option<Stale>,
        reason: PrincipalReviewReason,
    },
    /// Sessions of `role` on the item ended without finishing, and its recovery level leaves the
    /// next step to the principal: starting a session, commenting, editing or moving the item.
    Recovery {
        role: SessionRole,
        failures: usize,
        last: SessionId,
    },
    /// A comment on the item mentions the principal, who has not acted on the item since: their
    /// acting on it (commenting, editing, moving it), or marking its mentions read up to this one,
    /// takes it out of their inbox. What another principal does takes nothing out.
    Mention { comment: CommentId },
    /// An agent of the principal created the item as a draft, and no principal has acted on it
    /// since: opening, editing, commenting on or cancelling it takes it out of the inbox, and so does
    /// the principal marking it read, which leaves it a draft. A draft task in a draft bundle that
    /// an agent of the principal created does not wait by itself: the bundle stands for it.
    Draft,
}

/// Why a review waits for the principal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrincipalReviewReason {
    /// The review level has reached a step for the principal, or an agent escalated.
    Step,
    /// An agent's review requested changes after `rounds` rounds of them, as many as the review
    /// level's `max_rounds` allows: the open change requests did not send the work back.
    RoundLimit { rounds: u32 },
}

/// The daemon found that the work no longer merges into the target branch, after it offered the
/// review: its open change request on the item says in which files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stale {
    pub comment: CommentId,
    pub since_ms: u64,
}

/// What waits on a principal on one item that they can mark read: seen, and nothing to do now.
/// Marking it is not acting on the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unread {
    /// The mentions up to the comment `up_to`, the newest that waits.
    Mentions {
        up_to: CommentId,
    },
    Draft,
    DraftAndMentions {
        up_to: CommentId,
    },
}

impl Unread {
    /// `None` when nothing waits: neither the draft nor a mention, of which `newest_mention` is
    /// the last.
    pub fn new(draft_waits: bool, newest_mention: Option<CommentId>) -> Option<Self> {
        match (draft_waits, newest_mention) {
            (true, Some(up_to)) => Some(Unread::DraftAndMentions { up_to }),
            (true, None) => Some(Unread::Draft),
            (false, Some(up_to)) => Some(Unread::Mentions { up_to }),
            (false, None) => None,
        }
    }

    /// What marks it read on `item`.
    pub fn marks(self, item: ItemId) -> Vec<EventBody> {
        let mentions = |up_to| EventBody::MentionsRead(MentionsRead { item, up_to });
        let draft = EventBody::DraftRead(DraftRead { item });
        match self {
            Unread::Mentions { up_to } => vec![mentions(up_to)],
            Unread::Draft => vec![draft],
            Unread::DraftAndMentions { up_to } => vec![draft, mentions(up_to)],
        }
    }
}

/// The kind of an entry of the inbox: what waits in the state, on an item or as a push of the
/// principal that lost a fork of the target; or what the daemon keeps: a permission request that
/// an agent's session holds, what is wrong with its machine, a target branch that is missing or
/// shares no history with the tip the log names, a pull request that waits for the principal at the
/// origin, or approved work it could not merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Blocker,
    PrincipalReview,
    Recovery,
    Mention,
    Draft,
    Permission,
    MachineFault,
    LostPush,
    UnrelatedTarget,
    /// The target of a task is not in wf's repository, so nothing of the task goes on.
    MissingTarget,
    RewrittenOrigin,
    /// In merge mode `origin`, a pull request that waits for the principal at the origin.
    AtOrigin,
    /// Approved work that the device could not merge, as when its signer fails: it is tried
    /// again until it merges.
    CannotMerge,
}

impl InboxKind {
    /// The kind as `wf inbox --json` names it.
    pub fn as_str(self) -> &'static str {
        match self {
            InboxKind::Blocker => "blocker",
            InboxKind::PrincipalReview => "principal_review",
            InboxKind::Recovery => "recovery",
            InboxKind::Mention => "mention",
            InboxKind::Draft => "draft",
            InboxKind::Permission => "permission",
            InboxKind::MachineFault => "machine_fault",
            InboxKind::LostPush => "lost_push",
            InboxKind::UnrelatedTarget => "unrelated_target",
            InboxKind::MissingTarget => "missing_target",
            InboxKind::RewrittenOrigin => "rewritten_origin",
            InboxKind::AtOrigin => "at_origin",
            InboxKind::CannotMerge => "cannot_merge",
        }
    }
}

impl std::fmt::Display for InboxKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Waiting {
    pub fn kind(&self) -> InboxKind {
        match self {
            Waiting::Blocker { .. } => InboxKind::Blocker,
            Waiting::PrincipalReview { .. } => InboxKind::PrincipalReview,
            Waiting::Recovery { .. } => InboxKind::Recovery,
            Waiting::Mention { .. } => InboxKind::Mention,
            Waiting::Draft => InboxKind::Draft,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxEntry {
    /// The task, or for a mention or a draft also the bundle, that waits.
    pub item: ItemId,
    pub waiting: Waiting,
}

/// What a permission request held for the principal says: who asks to do what, and how to answer.
pub fn permission_waits(agent: Option<&str>, what: &str, session: SessionId) -> String {
    format!(
        "{} asks to {what}; `wf session allow {session}` or `wf session deny {session}`",
        agent.unwrap_or("an agent"),
        session = session.short()
    )
}

impl State {
    /// What waits on `principal`, the item changed last first. What waits on a principal, whoever
    /// it is (a review step or a recovery step for the principal), waits on every
    /// member; a blocker, a mention or a draft waits on the principal it names, and a blocker that
    /// would wait on who was removed on every owner. Permission requests
    /// are held by the daemon and are not part of the state.
    pub fn inbox(&self, principal: PrincipalKey) -> Vec<InboxEntry> {
        let mut entries: Vec<_> = self
            .live_tasks()
            .filter(|item| item.state() == TaskState::Review)
            .filter_map(|item| {
                let waiting = match self.review_status(item.id()) {
                    // Agent steps that are open come first: the principal is waited for only
                    // when no agent is.
                    Some(ReviewStatus::Awaiting { steps, .. })
                        if steps
                            .iter()
                            .all(|step| matches!(step, ReviewStep::Principal)) =>
                    {
                        let (commit, submitted) = self.submission(item.id())?;
                        Waiting::PrincipalReview {
                            commit,
                            stale: self.stale_since(item.id(), submitted.hlc),
                            reason: PrincipalReviewReason::Step,
                        }
                    }
                    Some(ReviewStatus::RoundLimitReached { rounds }) => {
                        let (commit, submitted) = self.submission(item.id())?;
                        Waiting::PrincipalReview {
                            commit,
                            stale: self.stale_since(item.id(), submitted.hlc),
                            reason: PrincipalReviewReason::RoundLimit { rounds },
                        }
                    }
                    // The merge task merges approved work, the daemon moves finished reviews to
                    // `done`, and a blocker, such as a check that fails on the target too, is
                    // listed below.
                    Some(ReviewStatus::Awaiting { .. })
                    | Some(ReviewStatus::NotNeeded { .. })
                    | Some(ReviewStatus::Approved { .. })
                    | Some(ReviewStatus::ChangesRequested)
                    | Some(ReviewStatus::Merged { .. })
                    | None => return None,
                };
                Some((
                    item.updated(),
                    InboxEntry {
                        item: item.id().into(),
                        waiting,
                    },
                ))
            })
            .collect();
        for item in self.live_tasks() {
            let roles = match item.state() {
                TaskState::Open | TaskState::Active => {
                    vec![SessionRole::Work, SessionRole::Supervise]
                }
                TaskState::Review => {
                    vec![
                        SessionRole::Review {
                            commit: None,
                            step: None,
                        },
                        SessionRole::Supervise,
                    ]
                }
                TaskState::Draft | TaskState::Done | TaskState::Cancelled => Vec::new(),
            };
            for role in roles {
                if let Recovery::WaitsForPrincipal { failures, last } =
                    self.recovery(item.id(), &role)
                {
                    entries.push((
                        item.updated(),
                        InboxEntry {
                            item: item.id().into(),
                            waiting: Waiting::Recovery {
                                role,
                                failures,
                                last,
                            },
                        },
                    ));
                }
            }
        }
        for blocker in self.standing_blockers() {
            let waits_on_them = match blocker.waits_on {
                WaitsOn::Principal(waited_on) => waited_on == principal,
                WaitsOn::Owners => self.is_owner(&principal),
                WaitsOn::Supervisor | WaitsOn::Agent(_) => false,
            };
            if waits_on_them {
                let Some(crate::item::TaskEntry::Live(item)) = self.task(blocker.item) else {
                    continue;
                };
                entries.push((
                    item.updated(),
                    InboxEntry {
                        item: blocker.item.into(),
                        waiting: Waiting::Blocker {
                            comment: blocker.comment,
                        },
                    },
                ));
            }
        }
        let resolver = self.resolver();
        for item in self.live_items() {
            for comment in waiting_mentions(item, principal, &resolver) {
                entries.push((
                    item.updated(),
                    InboxEntry {
                        item: item.id(),
                        waiting: Waiting::Mention { comment },
                    },
                ));
            }
        }
        for item in self.live_items() {
            if self.draft_waits(item, principal) {
                entries.push((
                    item.updated(),
                    InboxEntry {
                        item: item.id(),
                        waiting: Waiting::Draft,
                    },
                ));
            }
        }
        entries.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.item.cmp(&right.1.item)));
        entries.into_iter().map(|(_, entry)| entry).collect()
    }
}

impl State {
    /// The comments on `item`, oldest first, that mention `principal`, who did not write them, did
    /// not act on the item after them and did not mark them read. Writing a comment touches the
    /// item at the comment's own stamp for its writer only, so a principal's comment that mentions
    /// another waits on the other. A blocker waits in the inbox as a blocker.
    pub fn waiting_mentions(&self, item: &Item, principal: PrincipalKey) -> Vec<CommentId> {
        waiting_mentions(item, principal, &self.resolver())
    }

    /// What waits on `principal` on `item` that they can mark read, if anything does.
    pub fn unread(&self, item: ItemId, principal: PrincipalKey) -> Option<Unread> {
        let live = self
            .item(item)
            .filter(|item| item.archived_at().is_none())?;
        let draft_waits = self.draft_waits(live, principal);
        let newest_mention = self.waiting_mentions(live, principal).last().copied();
        Unread::new(draft_waits, newest_mention)
    }

    /// Whether `item` is a draft of an agent of `principal` that no principal has acted on and
    /// `principal` has not marked read, and that no bundle stands for.
    fn draft_waits(&self, item: &Item, principal: PrincipalKey) -> bool {
        by_agent_of(item, principal)
            && item.principal_touched().is_none()
            && !item.draft_read_by(principal)
            && self.is_draft_on_its_own(item.id(), principal)
    }

    /// Whether `item` is a draft, and not a task in a draft bundle of an agent of `principal`.
    /// Such a bundle was put before the principal with all it holds, and nothing in it starts until
    /// they open it: its draft tasks wait by themselves once it is no draft any more.
    fn is_draft_on_its_own(&self, item: ItemId, principal: PrincipalKey) -> bool {
        let is_draft = |bundle: &Bundle| bundle.state() == BundleState::Draft;
        match self.task_id(item) {
            Some(task) => self.task_including_archived(task).is_some_and(|task| {
                task.state() == TaskState::Draft
                    && !self.bundle_of(task).is_some_and(|bundle| {
                        is_draft(bundle)
                            && bundle.item().archived_at().is_none()
                            && by_agent_of(bundle.item(), principal)
                    })
            }),
            None => self
                .bundle_id(item)
                .and_then(|bundle| self.bundle(bundle))
                .is_some_and(is_draft),
        }
    }
}

/// Whether an agent of `principal` created `item`.
fn by_agent_of(item: &Item, principal: PrincipalKey) -> bool {
    matches!(item.author(), Actor::Agent { agent, .. } if agent.principal == principal)
}

/// [`State::waiting_mentions`], with the mentions resolved by `resolver`, which is costly to build
/// and so is built once for all the items.
fn waiting_mentions(item: &Item, principal: PrincipalKey, resolver: &Resolver) -> Vec<CommentId> {
    let mut mentions: Vec<_> = item
        .comments()
        .iter()
        .filter(|(_, comment)| comment.kind != CommentKind::Blocker)
        .filter(|(_, comment)| comment.by != Actor::Principal(principal))
        .filter(|(_, comment)| {
            item.touched_by(principal)
                .is_none_or(|touched| touched <= comment.at)
        })
        .filter(|(id, comment)| !item.mention_read(principal, comment.at, **id))
        .filter(|(_, comment)| {
            comment.tokens.iter().any(|token| match token {
                Token::Mention(mention) => {
                    resolver.mention(mention) == Some(MentionTarget::Principal(principal))
                }
                Token::ItemRef(_) | Token::CommentRef { .. } => false,
            })
        })
        .map(|(id, comment)| (comment.at, *id))
        .collect();
    mentions.sort();
    mentions.into_iter().map(|(_, id)| id).collect()
}

/// A number of review rounds, as the inbox and `wf task show` say it.
pub fn round_count(rounds: u32) -> String {
    match rounds {
        1 => "1 round".to_string(),
        _ => format!("{rounds} rounds"),
    }
}

/// A point in time, given in milliseconds since the epoch, as the inbox and the dashboard show it.
pub fn timestamp(at_ms: u64) -> String {
    jiff::Timestamp::from_millisecond(i64::try_from(at_ms).unwrap_or(i64::MAX))
        .map_or_else(|_| at_ms.to_string(), |at| at.to_string())
}

/// What the principal does once sessions of `role` on `item` did not finish.
fn recovery_to_do(item: ItemId, role: &SessionRole) -> String {
    match role {
        SessionRole::Work | SessionRole::Diagnose => format!(
            "comment with what to do differently, or `wf session start {}`",
            item.short()
        ),
        SessionRole::Review { .. } => {
            "review it yourself, or comment to have it tried again".to_string()
        }
        SessionRole::Supervise => {
            "answer the blocker, or comment to have it tried again".to_string()
        }
    }
}

impl State {
    /// The title the inbox shows for an item.
    pub fn inbox_title(&self, item: ItemId) -> String {
        match self.item(item) {
            Some(live) if live.archived_at().is_none() => live.title().to_string(),
            Some(_) | None => "(archived)".to_string(),
        }
    }

    /// What an entry of the inbox says to the principal, on a line that stands by itself: what
    /// waits, and [`Self::what_to_do`] about it.
    pub fn what_waits(&self, entry: &InboxEntry) -> String {
        let to_do = self.what_to_do(entry);
        match &entry.waiting {
            Waiting::Blocker { comment } => format!("blocker {}: {to_do}", comment.short()),
            Waiting::PrincipalReview {
                commit,
                stale: _,
                reason,
            } => match (reason, commit) {
                (PrincipalReviewReason::Step, Some(commit)) => {
                    format!("review of {}: {to_do}", commit.short())
                }
                (PrincipalReviewReason::Step, None) => {
                    format!("review of work without commits: {to_do}")
                }
                (PrincipalReviewReason::RoundLimit { rounds }, _) => format!(
                    "changes requested again after {}, the round limit: {to_do}",
                    round_count(*rounds)
                ),
            },
            Waiting::Recovery {
                role,
                failures,
                last,
            } => match self.task_id(entry.item) {
                Some(task) => self.recovery_waits(task, role, *failures, *last),
                None => String::new(),
            },
            Waiting::Mention { comment } => {
                let by = self
                    .item(entry.item)
                    .filter(|item| item.archived_at().is_none())
                    .and_then(|item| item.comments().get(comment))
                    .map_or_else(
                        || "someone".to_string(),
                        |written| speaker(self, &written.by),
                    );
                format!("{by} mentions you in {}: {to_do}", comment.short())
            }
            Waiting::Draft => {
                let by = self
                    .item(entry.item)
                    .filter(|item| item.archived_at().is_none())
                    .map_or_else(
                        || "an agent".to_string(),
                        |item| speaker(self, item.author()),
                    );
                format!("drafted by {by}: {to_do}")
            }
        }
    }

    /// What the principal does about an entry of the inbox, without what waits: for below a
    /// heading that says it.
    pub fn what_to_do(&self, entry: &InboxEntry) -> String {
        let item = entry.item.short();
        match &entry.waiting {
            Waiting::Blocker { comment } => format!(
                "answer with `wf comment {item} \"...\" --resolve {}`",
                comment.short()
            ),
            Waiting::PrincipalReview {
                commit,
                stale,
                reason,
            } => {
                let review = match (reason, commit) {
                    (PrincipalReviewReason::Step, Some(_)) => "`wf task diff`, then `wf review`",
                    (PrincipalReviewReason::Step, None) => "read it, then `wf review`",
                    (PrincipalReviewReason::RoundLimit { .. }, _) => {
                        "approve with `wf review --approve`, send it back with `wf review --request-changes`, or edit or cancel it"
                    }
                };
                match stale {
                    Some(stale) => format!(
                        "{review}. Stale since {}: it no longer merges into {}, see the daemon's change request {}",
                        timestamp(stale.since_ms),
                        self.task_id(entry.item)
                            .and_then(|task| self.target_of_id(task))
                            .map_or("its target", |target| target.as_str()),
                        stale.comment.short()
                    ),
                    None => review.to_string(),
                }
            }
            Waiting::Recovery { role, .. } => recovery_to_do(entry.item, role),
            Waiting::Mention { .. } => format!(
                "answer with `wf comment {item} \"...\"`, or mark it read with `wf mentions read {item}`"
            ),
            Waiting::Draft => {
                let (kind, releases) = match self.bundle_id(entry.item) {
                    Some(_) => ("bundle", "release its tasks"),
                    None => ("task", "release it"),
                };
                format!(
                    "{releases} with `wf {kind} open {item}`, edit it, cancel it with `wf {kind} cancel {item}`, or mark it read with `wf inbox read {item}`"
                )
            }
        }
    }

    /// What a recovery step that waits on the principal says: who ended last and how, and what
    /// to do.
    pub fn recovery_waits(
        &self,
        item: TaskId,
        role: &SessionRole,
        failures: usize,
        last: SessionId,
    ) -> String {
        let sessions = match (role, failures) {
            (SessionRole::Work, 1) => "a session".to_string(),
            (SessionRole::Work, _) => format!("{failures} sessions"),
            (SessionRole::Review { .. }, 1) => "a review session".to_string(),
            (SessionRole::Review { .. }, _) => format!("{failures} review sessions"),
            (SessionRole::Supervise, 1) => "a supervise session".to_string(),
            (SessionRole::Supervise, _) => format!("{failures} supervise sessions"),
            (SessionRole::Diagnose, 1) => "a diagnose session".to_string(),
            (SessionRole::Diagnose, _) => format!("{failures} diagnose sessions"),
        };
        let ended = self
            .session(last)
            .and_then(|session| {
                let reason = session.ended()?.reason.label();
                Some(format!("@{} {reason}", session.agent().name))
            })
            .unwrap_or_else(|| "the last one ended".to_string());
        let next = recovery_to_do(item.into(), role);
        format!("{sessions} did not finish (last: {ended}); {next}")
    }
}
