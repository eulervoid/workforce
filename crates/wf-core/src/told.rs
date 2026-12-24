//! What a live session is told: the comments on its item that someone else wrote, those on other
//! tasks and on bundles that mention the session or its agent, and an edit of its item's body that
//! someone else made. The daemon that runs the session keeps what it told, and tells the rest with
//! the next prompt.

use std::collections::BTreeSet;

use crate::hlc::Hlc;
use crate::id::{CommentId, EventId, ItemId, SessionId, TaskId};
use crate::identity::Actor;
use crate::item::TaskEntry;
use crate::refs::Token;
use crate::resolve::MentionTarget;
use crate::state::State;

/// What a session was told of what was written for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Told {
    pub comments: BTreeSet<CommentId>,
    /// The version of its item's body it was told last, by the event that wrote it; `None` when
    /// it is not known to have been told any.
    pub body: Option<EventId>,
}

impl Told {
    /// Adds what `more` tells: its comments, and its body when it tells one.
    pub fn extend(&mut self, more: Told) {
        self.comments.extend(more.comments);
        if more.body.is_some() {
            self.body = more.body;
        }
    }
}

/// An edit of the body of the session's item that the session was not told: the body as it is
/// now, which someone else wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyEdit {
    pub item: TaskId,
    /// The event that wrote the body as it is.
    pub version: EventId,
}

/// What was written for a session that it was not told.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Untold {
    /// Oldest first.
    pub comments: Vec<ItemComment>,
    pub body: Option<BodyEdit>,
}

impl Untold {
    pub fn is_empty(&self) -> bool {
        self.comments.is_empty() && self.body.is_none()
    }

    /// What the session is told once it is told this.
    pub fn told(&self) -> Told {
        Told {
            comments: self
                .comments
                .iter()
                .map(|written| written.comment)
                .collect(),
            body: self.body.map(|edit| edit.version),
        }
    }
}

/// A comment, with the item it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ItemComment {
    pub item: ItemId,
    pub comment: CommentId,
}

impl State {
    /// The comments written for `session`, oldest first: every comment on its item that it did not
    /// write, every comment on another live item, a task or a bundle, that
    /// mentions it, and every one there that mentions its agent and was written since the agent's
    /// previous session started. The brief tells all of them; later prompts tell those that came
    /// since.
    pub fn written_for(&self, session: SessionId) -> Vec<ItemComment> {
        self.written_for_at(session)
            .into_iter()
            .map(|(_, written)| written)
            .collect()
    }

    /// [`State::written_for`], each with when it was written.
    fn written_for_at(&self, session: SessionId) -> Vec<(Hlc, ItemComment)> {
        let Some(folded) = self.session(session) else {
            return Vec::new();
        };
        let agent = folded.agent();
        // The mentions of the agent before then were for its previous session, or its brief.
        let previous_start = self
            .sessions()
            .filter(|other| other.agent() == agent && other.started() < folded.started())
            .map(|other| other.started().hlc)
            .max();
        let resolver = self.resolver();
        let mut written = Vec::new();
        for item in self.live_items() {
            let own_item = item.id() == folded.task();
            for (id, comment) in item.comments() {
                if comment.session() == Some(session) {
                    continue;
                }
                let mentions_it = || {
                    comment.tokens.iter().any(|token| match token {
                        Token::Mention(mention) => match resolver.mention(mention) {
                            Some(MentionTarget::Session(mentioned)) => mentioned == session,
                            Some(MentionTarget::Agent(mentioned)) => {
                                mentioned == *agent
                                    && previous_start.is_none_or(|started| comment.at > started)
                            }
                            Some(MentionTarget::Principal(_)) | None => false,
                        },
                        Token::ItemRef(_) | Token::CommentRef { .. } => false,
                    })
                };
                if own_item || mentions_it() {
                    let written_comment = ItemComment {
                        item: item.id(),
                        comment: *id,
                    };
                    written.push((comment.at, written_comment));
                }
            }
        }
        written.sort_by_key(|(at, written)| (*at, written.comment));
        written
    }

    /// What was written for `session` that it was not `told`: the comments for it it was not told,
    /// and the body of its item when someone else wrote it since the version it was told.
    pub fn untold(&self, session: SessionId, told: &Told) -> Untold {
        let comments = self
            .written_for(session)
            .into_iter()
            .filter(|written| !told.comments.contains(&written.comment))
            .collect();
        let body = self.session(session).and_then(|folded| {
            let Some(TaskEntry::Live(item)) = self.task(folded.task()) else {
                return None;
            };
            let by_itself =
                matches!(item.item().body_by(), Actor::Agent { session: by, .. } if *by == session);
            (told.body != Some(item.item().body_version()) && !by_itself).then_some(BodyEdit {
                item: item.id(),
                version: item.item().body_version(),
            })
        });
        Untold { comments, body }
    }

    /// What the brief of `session` tells: every comment written for it, and the body of its item
    /// as it is.
    pub fn told_in_brief(&self, session: SessionId) -> Told {
        Told {
            comments: self
                .written_for(session)
                .into_iter()
                .map(|written| written.comment)
                .collect(),
            body: self.body_version_of(session).map(|(_, version)| version),
        }
    }

    /// What a session that goes on in the conversation of `previous` was told already, when that
    /// was `told`: the same, and what `previous` wrote itself, its own body of the item included.
    pub fn told_in_conversation(&self, previous: SessionId, mut told: Told) -> Told {
        for item in self.live_items() {
            let own = item
                .comments()
                .iter()
                .filter(|(_, comment)| comment.session() == Some(previous))
                .map(|(id, _)| *id);
            told.comments.extend(own);
        }
        if let Some(folded) = self.session(previous)
            && let Some(TaskEntry::Live(item)) = self.task(folded.task())
            && *item.item().body_by() == folded.actor()
        {
            told.body = Some(item.item().body_version());
        }
        told
    }

    /// What `session` counts as told when only the time of its last prompt, `prompted_ms`, is
    /// known: every comment for it written until then, and the body of its item if it was written
    /// until then.
    pub fn told_before(&self, session: SessionId, prompted_ms: u64) -> Told {
        Told {
            comments: self
                .written_for_at(session)
                .into_iter()
                .filter(|(at, _)| at.wall_ms() <= prompted_ms)
                .map(|(_, written)| written.comment)
                .collect(),
            body: self
                .body_version_of(session)
                .filter(|(at, _)| at.wall_ms() <= prompted_ms)
                .map(|(_, version)| version),
        }
    }

    /// When the body of the item of `session` was written as it is, and by which event.
    fn body_version_of(&self, session: SessionId) -> Option<(Hlc, EventId)> {
        let Some(TaskEntry::Live(item)) = self.task(self.session(session)?.task()) else {
            return None;
        };
        let stamp = item.item().body.stamp();
        Some((stamp.hlc, stamp.id))
    }
}
