//! Who a blocker waits on, and which blockers an agent can answer. Pure functions of the state.

use std::collections::BTreeSet;

use crate::id::{CommentId, SessionId, TaskId};
use crate::identity::{AgentId, PrincipalKey};
use crate::item::{Comment, Task};
use crate::refs::Token;
use crate::resolve::MentionTarget;
use crate::session::{AgentRole, SessionRole};
use crate::state::State;

/// Whoever has to resolve a blocker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitsOn {
    /// No one is named and agents with the `supervise` role exist: one of them answers it.
    Supervisor,
    /// The blocker mentions this agent first.
    Agent(AgentId),
    /// The blocker mentions this principal first, or no one is named and there is no supervisor.
    Principal(PrincipalKey),
    /// It would wait on somebody who is no member any more, or on an agent of theirs: the owners
    /// answer in their place, each of whom has it in the inbox.
    Owners,
}

/// A blocker that holds up a task ([`Task::standing_blockers`]) and who it waits on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandingBlocker {
    pub item: TaskId,
    pub comment: CommentId,
    pub waits_on: WaitsOn,
}

impl State {
    /// Who the open blocker `comment` on `item` waits on: the first principal or agent it mentions,
    /// otherwise a supervisor, otherwise the principal of whoever wrote it. The owners stand in for
    /// a principal who was removed, and for their agents.
    pub fn waits_on(&self, comment: &Comment) -> WaitsOn {
        let writer = comment.by.principal();
        let or_owners = |principal: PrincipalKey| match self.member(&principal) {
            Some(_) => WaitsOn::Principal(principal),
            None => WaitsOn::Owners,
        };
        let mentioned = comment.tokens.iter().find_map(|token| match token {
            Token::Mention(mention) => match self.mention(mention) {
                Some(target) => Some(match target {
                    MentionTarget::Agent(agent) => WaitsOn::Agent(agent),
                    MentionTarget::Session(session) => match self.session(session) {
                        Some(session) => WaitsOn::Agent(session.agent().clone()),
                        None => or_owners(writer),
                    },
                    MentionTarget::Principal(principal) => WaitsOn::Principal(principal),
                }),
                None => self.names_former_member(mention).then_some(WaitsOn::Owners),
            },
            Token::ItemRef(_) | Token::CommentRef { .. } => None,
        });
        match mentioned {
            Some(waits_on) => waits_on,
            None if self.has_supervisor() => WaitsOn::Supervisor,
            None => or_owners(writer),
        }
    }

    /// The blockers that hold up the live tasks, oldest first within a task.
    pub fn standing_blockers(&self) -> Vec<StandingBlocker> {
        self.live_tasks()
            .flat_map(|item| self.standing_blockers_of(item))
            .collect()
    }

    /// The blockers that hold up `item`, oldest first, and who each waits on: none once it is done
    /// or cancelled.
    pub fn standing_blockers_of(&self, item: &Task) -> Vec<StandingBlocker> {
        item.standing_blockers()
            .into_iter()
            .map(|(id, comment)| StandingBlocker {
                item: item.id(),
                comment: id,
                waits_on: self.waits_on(comment),
            })
            .collect()
    }

    /// Whether `agent` may answer `blocker`: it waits on a supervisor and the agent is one, or on
    /// the agent itself, whatever its roles.
    pub fn answers(&self, agent: &AgentId, blocker: &StandingBlocker) -> bool {
        match &blocker.waits_on {
            WaitsOn::Supervisor => self
                .agent(&agent.name, agent.principal)
                .is_some_and(|definition| definition.roles.contains(AgentRole::Supervise)),
            WaitsOn::Agent(waited_on) => waited_on == agent,
            WaitsOn::Principal(_) | WaitsOn::Owners => false,
        }
    }

    /// The items with a blocker `agent` can answer in a supervise session, oldest blocker first:
    /// the agent never worked on the item, no supervise session holds it but for the `expired`
    /// ones ([`State::expired`]), and the agent did not give up on supervising it since the
    /// blocker was written.
    pub fn supervisable(&self, agent: &AgentId, expired: &BTreeSet<SessionId>) -> Vec<TaskId> {
        let mut items: Vec<(crate::hlc::Hlc, TaskId)> = Vec::new();
        for item in self.live_tasks() {
            let Some(oldest) = self
                .standing_blockers_of(item)
                .into_iter()
                .filter(|blocker| self.answers(agent, blocker))
                .filter_map(|blocker| item.item().comments().get(&blocker.comment).map(|c| c.at))
                .min()
            else {
                continue;
            };
            let worked_on = self
                .sessions_of(item.id())
                .any(|session| session.agent() == agent && session.role() == SessionRole::Work);
            let supervised_now = self.held(item.id(), &SessionRole::Supervise, expired);
            let allowed = self
                .recovery(item.id(), &SessionRole::Supervise)
                .allows_attempt();
            if !worked_on && !supervised_now && allowed {
                items.push((oldest, item.id()));
            }
        }
        items.sort();
        items.into_iter().map(|(_, item)| item).collect()
    }

    /// Whether some agent has the `supervise` role.
    fn has_supervisor(&self) -> bool {
        self.agents()
            .any(|(_, definition)| definition.roles.contains(AgentRole::Supervise))
    }
}
