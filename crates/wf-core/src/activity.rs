//! What happened to an item, in order: its comments, its moves, edits and links, its sessions,
//! reviews and merges, and what other items did that changes it. Pure: the caller loads the
//! events from the log.

use std::collections::{BTreeMap, BTreeSet};

use crate::body::StepId;
use crate::crdt::SetChange;
use crate::event::{
    BundleChange, Change, CommentKind, Event, EventBody, SessionEnded, SessionTime, SessionUsage,
};
use crate::hlc::Hlc;
use crate::id::{CommentId, EventId, HashId, ItemId, MIN_PREFIX_LEN, SessionId, TaskId};
use crate::identity::Actor;
use crate::item::{BundleState, TaskState};
use crate::refs;
use crate::session::{CommitId, EndReason, SessionRole, Verdict};
use crate::state::State;

/// One thing that happened, by whom and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub event: EventId,
    pub at: Hlc,
    /// Who did it. For a session's start and end, the agent of the session.
    pub by: Actor,
    pub activity: Activity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    Created,
    Commented {
        comment: CommentId,
        kind: CommentKind,
        /// With the lines of the diff it is about above it, when it is about some.
        text: String,
        resolves: Vec<CommentId>,
        step: Option<StepId>,
    },
    /// A move someone made; moves carried out for a session are part of its start or end.
    Moved {
        to: TaskState,
        because: Option<CommentId>,
    },
    Edited(Change),
    /// A body edit that lost to a concurrent one: its author had not seen the edit that won.
    BodyOverwritten {
        body: String,
    },
    DependsOn(SetChange<TaskId>),
    /// A move of a bundle; it gates its members and never moves them.
    BundleMoved {
        to: BundleState,
        because: Option<CommentId>,
    },
    BundleEdited(BundleChange),
    Archived,
    Unarchived,
    SessionStarted {
        session: SessionId,
        role: SessionRole,
    },
    SessionEnded {
        session: SessionId,
        reason: EndReason,
        /// Where the end moved the item, unless it stayed where it was.
        moved_to: Option<TaskState>,
        because: Option<CommentId>,
        /// Where the branch was: what a submission hands in.
        head: Option<CommitId>,
    },
    Reviewed {
        commit: Option<CommitId>,
        verdict: Verdict,
        because: Option<CommentId>,
    },
    Merged {
        commit: CommitId,
    },
    /// A dependency was moved to `done` or `cancelled`.
    DependencyFinished {
        item: TaskId,
        to: TaskState,
    },
    /// Another item started or stopped depending on this one.
    Dependent(SetChange<TaskId>),
    /// Another item's body or a comment on it refers to this one, or to `comment` on it.
    ReferencedIn {
        item: ItemId,
        comment: Option<CommentId>,
    },
}

impl State {
    /// The activity of `item`, in fold order, from `events`: the log, or as much of it as is at
    /// hand. A comment whose event is missing is left out.
    pub fn activity(&self, item: ItemId, events: &[Event]) -> Vec<Entry> {
        let mut events: Vec<&Event> = events.iter().filter(|event| self.counts(event)).collect();
        // An id is a hash of the event: compare them only where the clocks tie.
        events.sort_by(|one, other| {
            (one.content.hlc.cmp(&other.content.hlc)).then_with(|| one.id().cmp(&other.id()))
        });
        // When the item was created, where it is known, to tell its creation apart without
        // hashing every other.
        let (depends_on, created_at): (Vec<TaskId>, Option<Hlc>) =
            match (self.task_id(item)).and_then(|task| self.task_including_archived(task)) {
                Some(task) => (
                    task.depends_on().values().copied().collect(),
                    Some(task.created()),
                ),
                None => (Vec::new(), None),
            };
        let resolver = self.resolver();
        // Every reference to this item has the start of its id: text without it is not parsed.
        let id_start = item.to_base32()[..MIN_PREFIX_LEN].to_owned();
        // What of this item `text` refers to: the item itself (`None`) or its comments.
        let referenced_here = |text: &str| -> BTreeSet<Option<CommentId>> {
            if !text.contains(&id_start) {
                return BTreeSet::new();
            }
            refs::parse(text)
                .iter()
                .filter_map(|token| resolver.reference(token))
                .filter(|reference| reference.item() == item)
                .map(|reference| reference.comment())
                .collect()
        };
        // The last move each session made: its end's, when it is not the start's.
        let mut session_moves: BTreeMap<SessionId, TaskState> = BTreeMap::new();
        for event in &events {
            if let EventBody::TaskMoved(moved) = &event.content.body
                && ItemId::from(moved.task) == item
                && let Some(session) = moved.by_session
            {
                session_moves.insert(session, moved.to);
            }
        }

        let overwritten = overwritten_body_edits(item, &events);

        let mut entries = Vec::new();
        for event in events {
            let content = &event.content;
            let session_actor = |session: SessionId| {
                self.session(session)
                    .map_or(content.actor.clone(), |folded| Actor::Agent {
                        agent: folded.agent().clone(),
                        session,
                    })
            };
            let mut by = content.actor.clone();
            let mut referenced_in = |other: ItemId, referenced: BTreeSet<Option<CommentId>>| {
                entries.extend(referenced.into_iter().map(|comment| Entry {
                    event: event.id(),
                    at: content.hlc,
                    by: content.actor.clone(),
                    activity: Activity::ReferencedIn {
                        item: other,
                        comment,
                    },
                }));
            };
            let activity = match &content.body {
                EventBody::TaskCreated(_)
                    if created_at.is_none_or(|at| at == content.hlc)
                        && ItemId::from(event.id()) == item =>
                {
                    Activity::Created
                }
                EventBody::TaskCreated(created) => {
                    referenced_in(event.id().into(), referenced_here(&created.body));
                    if !created
                        .depends_on
                        .iter()
                        .any(|target| ItemId::from(*target) == item)
                    {
                        continue;
                    }
                    Activity::Dependent(SetChange::Add(event.id().into()))
                }
                EventBody::BundleCreated(_) if ItemId::from(event.id()) == item => {
                    Activity::Created
                }
                EventBody::BundleCreated(created) => {
                    referenced_in(event.id().into(), referenced_here(&created.body));
                    continue;
                }
                EventBody::BundleEdited(edited) if ItemId::from(edited.bundle) == item => {
                    for change in &edited.changes {
                        entries.push(Entry {
                            event: event.id(),
                            at: content.hlc,
                            by: by.clone(),
                            activity: Activity::BundleEdited(change.clone()),
                        });
                    }
                    continue;
                }
                EventBody::BundleEdited(edited) => {
                    let referenced = edited
                        .changes
                        .iter()
                        .flat_map(|change| match change {
                            BundleChange::Body(body) => referenced_here(body),
                            BundleChange::Title(_)
                            | BundleChange::Priority(_)
                            | BundleChange::Target(_) => BTreeSet::new(),
                        })
                        .collect();
                    referenced_in(edited.bundle.into(), referenced);
                    continue;
                }
                EventBody::BundleMoved(moved) if ItemId::from(moved.bundle) == item => {
                    Activity::BundleMoved {
                        to: moved.to,
                        because: moved.because,
                    }
                }
                EventBody::Commented(comment) if comment.item == item => Activity::Commented {
                    comment: event.id().into(),
                    kind: comment.kind,
                    text: comment.text_with_lines(),
                    resolves: comment.resolves.clone(),
                    step: comment.step,
                },
                EventBody::Commented(comment) => {
                    referenced_in(comment.item, referenced_here(&comment.text));
                    continue;
                }
                EventBody::TaskMoved(moved) if ItemId::from(moved.task) == item => {
                    match moved.by_session {
                        Some(_) => continue,
                        None => Activity::Moved {
                            to: moved.to,
                            because: moved.because,
                        },
                    }
                }
                EventBody::TaskMoved(moved) if depends_on.contains(&moved.task) => match moved.to {
                    finished @ (TaskState::Done | TaskState::Cancelled) => {
                        Activity::DependencyFinished {
                            item: moved.task,
                            to: finished,
                        }
                    }
                    TaskState::Draft | TaskState::Open | TaskState::Active | TaskState::Review => {
                        continue;
                    }
                },
                EventBody::TaskEdited(edited) if ItemId::from(edited.task) == item => {
                    for change in &edited.changes {
                        let activity = match change {
                            Change::Body(body) if overwritten.contains(&event.id()) => {
                                Activity::BodyOverwritten { body: body.clone() }
                            }
                            Change::Title(_)
                            | Change::Body(_)
                            | Change::Priority(_)
                            | Change::Labels(_)
                            | Change::Requires(_)
                            | Change::ReviewLevel(_)
                            | Change::StepDone { .. }
                            | Change::RecoveryLevel(_)
                            | Change::Bundle(_)
                            | Change::Target(_) => Activity::Edited(change.clone()),
                        };
                        entries.push(Entry {
                            event: event.id(),
                            at: content.hlc,
                            by: by.clone(),
                            activity,
                        });
                    }
                    continue;
                }
                EventBody::TaskEdited(edited) => {
                    let referenced = edited
                        .changes
                        .iter()
                        .flat_map(|change| match change {
                            Change::Body(body) => referenced_here(body),
                            Change::Title(_)
                            | Change::Priority(_)
                            | Change::Labels(_)
                            | Change::Requires(_)
                            | Change::ReviewLevel(_)
                            | Change::StepDone { .. }
                            | Change::RecoveryLevel(_)
                            | Change::Bundle(_)
                            | Change::Target(_) => BTreeSet::new(),
                        })
                        .collect();
                    referenced_in(edited.task.into(), referenced);
                    continue;
                }
                EventBody::TaskLinked(linked) if ItemId::from(linked.task) == item => {
                    Activity::DependsOn(linked.depends_on.clone())
                }
                EventBody::TaskLinked(linked) => match &linked.depends_on {
                    SetChange::Add(target) if ItemId::from(*target) == item => {
                        Activity::Dependent(SetChange::Add(linked.task))
                    }
                    SetChange::Remove { value, observed } if ItemId::from(*value) == item => {
                        Activity::Dependent(SetChange::Remove {
                            value: linked.task,
                            observed: observed.clone(),
                        })
                    }
                    SetChange::Add(_) | SetChange::Remove { .. } => continue,
                },
                EventBody::ItemArchived(reference) if reference.item == item => Activity::Archived,
                EventBody::ItemUnarchived(reference) if reference.item == item => {
                    Activity::Unarchived
                }
                EventBody::SessionStarted(started) if ItemId::from(started.task) == item => {
                    let session = SessionId::from(event.id());
                    by = session_actor(session);
                    Activity::SessionStarted {
                        session,
                        role: started.role.clone(),
                    }
                }
                EventBody::SessionEnded(ended)
                    if self
                        .session(ended.session)
                        .is_some_and(|session| ItemId::from(session.task()) == item) =>
                {
                    by = session_actor(ended.session);
                    let moved_to = session_moves
                        .get(&ended.session)
                        .filter(|to| **to != TaskState::Active)
                        .copied();
                    Activity::SessionEnded {
                        session: ended.session,
                        reason: ended.reason,
                        moved_to,
                        because: ended.because,
                        head: ended.head,
                    }
                }
                EventBody::Reviewed(review) if ItemId::from(review.task) == item => {
                    Activity::Reviewed {
                        commit: review.commit,
                        verdict: review.verdict,
                        because: review.because,
                    }
                }
                EventBody::Merged(merged) if ItemId::from(merged.task) == item => {
                    Activity::Merged {
                        commit: merged.commit,
                    }
                }
                // Events of other items, and events that are not about items.
                EventBody::TaskMoved(_)
                | EventBody::ItemArchived(_)
                | EventBody::ItemUnarchived(_)
                | EventBody::SessionStarted(_)
                | EventBody::SessionEnded(_)
                | EventBody::Reviewed(_)
                | EventBody::Merged(_)
                | EventBody::BundleMoved(_)
                | EventBody::TargetMoved(_)
                | EventBody::MergeClaimed(_)
                | EventBody::CheckRun(_)
                | EventBody::Genesis(_)
                | EventBody::PolicySet(_)
                | EventBody::WorkforceRenamed(_)
                | EventBody::AgentDefined(_)
                | EventBody::AgentRemoved(_)
                | EventBody::InviteCreated(_)
                | EventBody::DeviceBound(_)
                | EventBody::MemberJoined(_)
                | EventBody::DeviceProfile(_)
                | EventBody::ForkAnnounced(_)
                | EventBody::SessionUsage(_)
                | EventBody::SessionTime(_)
                | EventBody::MentionsRead(_)
                | EventBody::DraftRead(_)
                | EventBody::HoldPlaced(_)
                | EventBody::HoldLifted(_)
                | EventBody::DeviceRemoved(_)
                | EventBody::OwnerAdded(_)
                | EventBody::OwnerRemoved(_)
                | EventBody::MemberRemoved(_)
                | EventBody::Unknown { .. } => continue,
            };
            entries.push(Entry {
                event: event.id(),
                at: content.hlc,
                by,
                activity,
            });
        }
        entries
    }
}

impl State {
    /// Whether `event` can show in the [`activity`](Self::activity) of `item`: it is about the
    /// item, moves one of its dependencies, links to it or mentions its id. Cheap, so that a
    /// reader of the log can leave the rest out; the activity decides what shows.
    pub fn can_be_activity_of(&self, item: ItemId, event: &Event) -> bool {
        let mentions = |text: &str| text.contains(&item.to_base32()[..MIN_PREFIX_LEN]);
        match &event.content.body {
            EventBody::TaskCreated(created) => {
                ItemId::from(event.id()) == item
                    || mentions(&created.body)
                    || created
                        .depends_on
                        .iter()
                        .any(|target| ItemId::from(*target) == item)
            }
            EventBody::BundleCreated(created) => {
                ItemId::from(event.id()) == item || mentions(&created.body)
            }
            EventBody::BundleEdited(edited) => {
                ItemId::from(edited.bundle) == item
                    || edited.changes.iter().any(|change| match change {
                        BundleChange::Body(body) => mentions(body),
                        BundleChange::Title(_)
                        | BundleChange::Priority(_)
                        | BundleChange::Target(_) => false,
                    })
            }
            EventBody::Commented(comment) => comment.item == item || mentions(&comment.text),
            EventBody::TaskEdited(edited) => {
                ItemId::from(edited.task) == item
                    || edited.changes.iter().any(|change| match change {
                        Change::Body(body) => mentions(body),
                        Change::Title(_)
                        | Change::Priority(_)
                        | Change::Labels(_)
                        | Change::Requires(_)
                        | Change::ReviewLevel(_)
                        | Change::StepDone { .. }
                        | Change::RecoveryLevel(_)
                        | Change::Bundle(_)
                        | Change::Target(_) => false,
                    })
            }
            EventBody::TaskMoved(moved) => {
                ItemId::from(moved.task) == item
                    || self
                        .task_id(item)
                        .and_then(|task| self.task_including_archived(task))
                        .is_some_and(|task| {
                            (task.depends_on().values()).any(|target| *target == moved.task)
                        })
            }
            EventBody::TaskLinked(linked) => {
                ItemId::from(linked.task) == item
                    || match &linked.depends_on {
                        SetChange::Add(target) | SetChange::Remove { value: target, .. } => {
                            ItemId::from(*target) == item
                        }
                    }
            }
            EventBody::ItemArchived(_)
            | EventBody::ItemUnarchived(_)
            | EventBody::SessionStarted(_)
            | EventBody::SessionEnded(_)
            | EventBody::Reviewed(_)
            | EventBody::Merged(_)
            | EventBody::MergeClaimed(_)
            | EventBody::BundleMoved(_) => self.item_of(event) == Some(item),
            EventBody::Genesis(_)
            | EventBody::TargetMoved(_)
            | EventBody::PolicySet(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::InviteCreated(_)
            | EventBody::DeviceBound(_)
            | EventBody::MemberJoined(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::CheckRun(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::Unknown { .. } => false,
        }
    }

    /// The item an event is about, if it is about one: also one that only a void event created.
    pub fn item_of(&self, event: &Event) -> Option<ItemId> {
        match &event.content.body {
            EventBody::TaskCreated(_) | EventBody::BundleCreated(_) => Some(event.id().into()),
            EventBody::BundleEdited(edited) => Some(edited.bundle.into()),
            EventBody::BundleMoved(moved) => Some(moved.bundle.into()),
            EventBody::Commented(comment) => Some(comment.item),
            EventBody::TaskMoved(moved) => Some(moved.task.into()),
            EventBody::TaskEdited(edited) => Some(edited.task.into()),
            EventBody::TaskLinked(linked) => Some(linked.task.into()),
            EventBody::ItemArchived(reference) | EventBody::ItemUnarchived(reference) => {
                Some(reference.item)
            }
            EventBody::SessionStarted(started) => Some(started.task.into()),
            EventBody::SessionEnded(SessionEnded { session, .. })
            | EventBody::SessionUsage(SessionUsage { session, .. })
            | EventBody::SessionTime(SessionTime { session, .. }) => {
                let workforce = self.workforce.as_ref()?;
                let session = workforce.admitted_session(session)?;
                Some(session.task().into())
            }
            EventBody::Reviewed(review) => Some(review.task.into()),
            EventBody::Merged(merged) => Some(merged.task.into()),
            EventBody::MergeClaimed(claimed) => Some(claimed.task.into()),
            EventBody::CheckRun(run) => Some(run.task.into()),
            EventBody::MentionsRead(read) => Some(read.item),
            EventBody::DraftRead(read) => Some(read.item),
            EventBody::Genesis(_)
            | EventBody::TargetMoved(_)
            | EventBody::PolicySet(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::InviteCreated(_)
            | EventBody::DeviceBound(_)
            | EventBody::MemberJoined(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::Unknown { .. } => None,
        }
    }
}

/// The body edits of `item` that lost to a concurrent edit: every one that is neither the edit
/// that won, the latest by `(hlc, id)`, nor in its causal past. `events` are in fold order.
fn overwritten_body_edits(item: ItemId, events: &[&Event]) -> BTreeSet<EventId> {
    let edits_body = |event: &&&Event| {
        let EventBody::TaskEdited(edited) = &event.content.body else {
            return false;
        };
        ItemId::from(edited.task) == item
            && edited
                .changes
                .iter()
                .any(|change| matches!(change, Change::Body(_)))
    };
    let body_edits: Vec<EventId> = events
        .iter()
        .filter(edits_body)
        .map(|event| event.id())
        .collect();
    // With one edit or none, none lost; this spares hashing every event for `by_id`.
    let [.., _, winner] = body_edits[..] else {
        return BTreeSet::new();
    };
    let by_id: BTreeMap<EventId, &Event> =
        events.iter().map(|event| (event.id(), *event)).collect();
    let mut seen = BTreeSet::new();
    let mut waiting = vec![winner];
    while let Some(id) = waiting.pop() {
        let Some(event) = by_id.get(&id) else {
            continue;
        };
        for parent in event.content.prev.iter().chain(&event.content.deps) {
            if seen.insert(*parent) {
                waiting.push(*parent);
            }
        }
    }
    body_edits
        .into_iter()
        .filter(|edit| *edit != winner && !seen.contains(edit))
        .collect()
}
