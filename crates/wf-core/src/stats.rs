//! How the workforce is doing: counts over tasks and sessions, at a time given by the caller.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::event::{CheckOutcome, CheckStage, CommentKind};
use crate::id::TaskId;
use crate::identity::{Actor, AgentId};
use crate::item::{Task, TaskState};
use crate::name::CommandName;
use crate::review::ReviewStatus;
use crate::session::{EndReason, Outcome, Session, SessionRole, Verdict};
use crate::state::State;
use crate::supervision::WaitsOn;
use crate::usage::{Tokens, ToolKind};

/// The span "lately" covers: the last seven days.
pub const RECENT_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// What a set of sessions used, summed over the counts of those that have one (SPEC §13). Each
/// figure is the harness's: what it left out is counted as left out, not estimated.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UsageStats {
    /// The sessions whose count is in the sums.
    pub counted: usize,
    /// The sessions without a count yet, live ones included: left out of the sums.
    pub uncounted: usize,
    pub tokens: Tokens,
    /// The harness's estimate in each currency, an ISO 4217 code, in millionths of its unit. Not
    /// what was paid, and currencies are not added up.
    pub cost: BTreeMap<String, u64>,
    pub turns: u64,
    /// Turns whose tokens the harness did not report: the tokens leave them out.
    pub turns_without_tokens: u64,
    /// Turns whose cost the harness did not report: the cost leaves them out.
    pub turns_without_cost: u64,
    /// The time the agents spent in turns, in milliseconds.
    pub turn_time_ms: u64,
    pub tool_calls: u64,
    /// Tool calls that ended failed, those denied included.
    pub failed_tool_calls: u64,
    /// Where the time in turns went, of the sessions whose count says.
    pub time: TimeStats,
}

/// Where the time in turns of a set of sessions went, summed over those whose count says it
/// (SPEC §13): the time tools ran, and the rest, the model's. The harness does not say how much of
/// the model's time was thinking and how much writing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TimeStats {
    /// The sessions whose time is in the sums.
    pub counted: usize,
    /// The sessions without: not counted yet, live ones included, or counted before tool time
    /// was. Left out of the sums, not taken as time without tools.
    pub uncounted: usize,
    /// The time in turns of the counted sessions, in milliseconds.
    pub turn_time_ms: u64,
    /// The time tools ran in those turns; calls at the same time count once.
    pub tool_time_ms: u64,
    /// The time calls of each kind ran. Kinds at the same time each count it, so these can sum to
    /// more than `tool_time_ms`.
    pub by_kind: BTreeMap<ToolKind, u64>,
    /// The time `execute` calls ran, by their command, counted as `by_kind` is.
    pub by_command: BTreeMap<String, u64>,
}

impl TimeStats {
    /// The time in turns that no tool ran: the model's.
    pub fn model_time_ms(&self) -> u64 {
        self.turn_time_ms.saturating_sub(self.tool_time_ms)
    }

    fn add(&mut self, session: &Session) {
        // Both come from one pass over the transcript; another counting of either is a recount
        // that has not reached the other yet.
        let (Some(usage), Some(tool_time)) = (session.usage(), session.tool_time()) else {
            self.uncounted += 1;
            return;
        };
        if usage.counting != tool_time.counting {
            self.uncounted += 1;
            return;
        }
        self.counted += 1;
        self.turn_time_ms = self.turn_time_ms.saturating_add(usage.turn_time_ms);
        self.tool_time_ms = self.tool_time_ms.saturating_add(tool_time.total_ms);
        for (kind, millis) in &tool_time.by_kind {
            let sum = self.by_kind.entry(*kind).or_default();
            *sum = sum.saturating_add(*millis);
        }
        for (command, millis) in &tool_time.by_command {
            let sum = self.by_command.entry(command.clone()).or_default();
            *sum = sum.saturating_add(*millis);
        }
    }
}

impl UsageStats {
    fn add(&mut self, session: &Session) {
        self.time.add(session);
        let Some(usage) = session.usage() else {
            self.uncounted += 1;
            return;
        };
        self.counted += 1;
        self.tokens.add(usage.total_tokens());
        for (currency, micros) in &usage.cost {
            let sum = self.cost.entry(currency.clone()).or_default();
            *sum = sum.saturating_add(*micros);
        }
        self.turns += u64::from(usage.turns);
        self.turns_without_tokens += u64::from(usage.turns_without_tokens);
        self.turns_without_cost += u64::from(usage.turns_without_cost);
        self.turn_time_ms = self.turn_time_ms.saturating_add(usage.turn_time_ms);
        self.tool_calls += u64::from(usage.tool_calls);
        self.failed_tool_calls += u64::from(usage.failed_tool_calls);
    }

    /// The whole cost, when it is known: every session counted, every turn's cost reported, in
    /// one currency.
    pub fn whole_cost(&self) -> Option<(&str, u64)> {
        if self.uncounted > 0 || self.turns_without_cost > 0 || self.cost.len() != 1 {
            return None;
        }
        self.cost
            .iter()
            .next()
            .map(|(currency, micros)| (currency.as_str(), *micros))
    }

    /// Whether there is no cost to know: every session counted, none with a turn that left its
    /// cost out, and no cost in any currency, as when no session ran or none answered a prompt.
    fn nothing_to_cost(&self) -> bool {
        self.uncounted == 0 && self.turns_without_cost == 0 && self.cost.is_empty()
    }
}

/// How the workforce is doing as a whole.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProjectStats {
    /// Tasks that reached a done state in the last seven days.
    pub done_lately: usize,
    /// Of those, the ones whose work was sent back at least once, at any time: with a change
    /// request, of a reviewer or of the daemon for a conflict or a check that failed.
    pub sent_back_lately: usize,
    /// For those tasks, the median time from their first work session to done, in milliseconds.
    pub median_lead_ms: Option<u64>,
    /// Work sessions that ended as attempts: all but the interrupted and the cancelled.
    pub attempts: usize,
    /// Of those, the ones that did not submit: released, timed out or failed.
    pub failed_attempts: usize,
    /// The attempts that ended in the last seven days.
    pub attempts_lately: usize,
    /// Of those, the ones that did not submit.
    pub failed_attempts_lately: usize,
    /// Tasks whose work was merged.
    pub merged: usize,
    /// The change requests written on those tasks.
    pub change_requests: usize,
    /// What all sessions used, archived tasks' included.
    pub usage: UsageStats,
    /// For the tasks done lately whose whole cost is known, the median of it in each currency.
    pub median_done_cost: BTreeMap<String, u64>,
    /// The tasks done lately left out of `median_done_cost`: a session not counted, a turn
    /// without cost, or a cost in more than one currency. Tasks with no cost to know, done
    /// without sessions or with only sessions that had no turn, are in neither.
    pub done_cost_unknown: usize,
}

/// How an agent is doing, over all its sessions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AgentStats {
    pub sessions: usize,
    pub live: usize,
    /// Sessions that ended doing what they were started for: submitted, reviewed, supervised or
    /// diagnosed.
    pub finished: usize,
    /// Sessions that released, timed out or failed.
    pub failed: usize,
    /// The median time an ended session ran, in milliseconds.
    pub median_duration_ms: Option<u64>,
    pub usage: UsageStats,
}

/// How long the work on a task took, how many rounds it went through, and what it used.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TaskStats {
    /// Its sessions of every role, live ones included.
    pub sessions: usize,
    /// The work sessions that submitted: each starts a round of review.
    pub submissions: usize,
    pub change_requests: usize,
    /// From the start of its first work session to done, in milliseconds; `None` until it is
    /// done.
    pub lead_ms: Option<u64>,
    /// What its sessions of every role used, on any device.
    pub usage: UsageStats,
    /// What the runs of the checks on the merge of its work took.
    pub checks: CheckStats,
    /// Where its own time went, from its creation to now or to its end.
    pub time: TaskTime,
}

/// What runs of the checks took, from the `CheckRun`s of the log (SPEC §10).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CheckStats {
    /// The runs at submission.
    pub at_submission: usize,
    /// The runs before the target moved.
    pub at_merge: usize,
    /// The time the checks ran, on the merge results and on the target's tree after a failure.
    pub ran_ms: u64,
    /// The time the runs waited for the check worktree, which another run held.
    pub waited_ms: u64,
    /// The time each check ran, over all runs.
    pub by_check: BTreeMap<CommandName, u64>,
    /// The checks that did not run, as they passed on the same tree before.
    pub skipped: usize,
}

/// Where the time of a task went, on the wall clock of its events, up to its end (done or
/// cancelled) or to now. Spans that overlap in one figure count once; the figures overlap each
/// other, as a principal's review can wait while a session runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TaskTime {
    /// From its creation to the start of its first session, or to its end without one.
    pub before_sessions_ms: u64,
    /// While any of its sessions ran.
    pub in_sessions_ms: u64,
    /// While it waited on a principal: each blocker that waits on one, until the comment that
    /// resolved it, and each review of a principal, from the submission or the agent's verdict
    /// it came after to the principal's verdict.
    pub waiting_on_principal_ms: u64,
    /// From the approval of its work to the merge, or to now while it waits for the merge; `None`
    /// for work not approved.
    pub approval_to_merge_ms: Option<u64>,
}

fn median(mut values: Vec<u64>) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[values.len() / 2])
}

impl State {
    /// How the workforce is doing at `now_ms`, archived tasks included.
    pub fn project_stats(&self, now_ms: u64) -> ProjectStats {
        let mut stats = ProjectStats::default();
        let mut leads = Vec::new();
        let mut costs: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for item in self.tasks_including_archived() {
            let done_at = item.state.stamp().hlc.wall_ms();
            let done = item.state() == TaskState::Done;
            if done && now_ms.saturating_sub(done_at) <= RECENT_MS {
                stats.done_lately += 1;
                stats.sent_back_lately += usize::from(change_requests(item) > 0);
                leads.extend(self.lead_ms(item));
                let usage = self.usage_of(item.id());
                match usage.whole_cost() {
                    Some((currency, micros)) => {
                        costs.entry(currency.to_owned()).or_default().push(micros);
                    }
                    // Done without sessions, or with sessions that had no turn.
                    None if usage.nothing_to_cost() => {}
                    None => stats.done_cost_unknown += 1,
                }
            }
            if item.merges().next().is_some() {
                stats.merged += 1;
                stats.change_requests += change_requests(item);
            }
        }
        stats.median_lead_ms = median(leads);
        stats.median_done_cost = costs
            .into_iter()
            .filter_map(|(currency, costs)| Some((currency, median(costs)?)))
            .collect();
        for session in self.sessions() {
            stats.usage.add(session);
            let Some(ended) = session.ended() else {
                continue;
            };
            if session.role() != SessionRole::Work {
                continue;
            }
            let failed = match ended.reason.outcome() {
                Outcome::Submitted | Outcome::Finished => false,
                Outcome::Failed => true,
                Outcome::Neither => continue,
            };
            stats.attempts += 1;
            stats.failed_attempts += usize::from(failed);
            if now_ms.saturating_sub(ended.at().wall_ms()) <= RECENT_MS {
                stats.attempts_lately += 1;
                stats.failed_attempts_lately += usize::from(failed);
            }
        }
        stats
    }

    /// How the work on `task` went, archived or not, at `now_ms`. `None` for a task that does
    /// not exist.
    pub fn task_stats(&self, item: TaskId, now_ms: u64) -> Option<TaskStats> {
        let item = self.workforce.as_ref()?.tasks.get(&item)?;
        let mut stats = TaskStats {
            lead_ms: self.lead_ms(item),
            change_requests: change_requests(item),
            checks: check_stats(item),
            time: self.task_time(item, now_ms),
            ..TaskStats::default()
        };
        for session in self.sessions_of(item.id()) {
            stats.sessions += 1;
            stats.usage.add(session);
            if let Some(ended) = session.ended()
                && matches!(ended.reason.outcome(), Outcome::Submitted)
            {
                stats.submissions += 1;
            }
        }
        Some(stats)
    }

    /// What the sessions of `task` used.
    fn usage_of(&self, item: TaskId) -> UsageStats {
        let mut usage = UsageStats::default();
        for session in self.sessions_of(item) {
            usage.add(session);
        }
        usage
    }

    /// From the start of the first work session of `task` to its move to done; `None` unless it
    /// is done and was worked on.
    fn lead_ms(&self, item: &Task) -> Option<u64> {
        if item.state() != TaskState::Done {
            return None;
        }
        let first_work = self
            .sessions_of(item.id())
            .filter(|session| session.role() == SessionRole::Work)
            .map(|session| session.started().hlc.wall_ms())
            .min()?;
        Some(item.state.stamp().hlc.wall_ms().saturating_sub(first_work))
    }

    /// How `agent` is doing, over all its sessions.
    pub fn agent_stats(&self, agent: &AgentId) -> AgentStats {
        let mut stats = AgentStats::default();
        let mut durations = Vec::new();
        for session in self.sessions().filter(|session| session.agent() == agent) {
            stats.sessions += 1;
            stats.usage.add(session);
            let Some(ended) = session.ended() else {
                stats.live += 1;
                continue;
            };
            match ended.reason.outcome() {
                Outcome::Submitted | Outcome::Finished => stats.finished += 1,
                Outcome::Failed => stats.failed += 1,
                Outcome::Neither => {}
            }
            durations.push(duration_ms(session));
        }
        stats.median_duration_ms = median(durations);
        stats
    }
}

/// How many change requests were written on `task`, whoever wrote them, resolved ones included.
fn change_requests(item: &Task) -> usize {
    item.item()
        .comments()
        .values()
        .filter(|comment| comment.kind.is_change_request())
        .count()
}

fn check_stats(item: &Task) -> CheckStats {
    let mut stats = CheckStats::default();
    for run in item.check_runs() {
        match run.stage {
            CheckStage::Submission { .. } => stats.at_submission += 1,
            CheckStage::Merge => stats.at_merge += 1,
        }
        stats.waited_ms = stats.waited_ms.saturating_add(run.waited_ms);
        for check in &run.checks {
            if check.outcome == CheckOutcome::Skipped {
                stats.skipped += 1;
                continue;
            }
            let ran = check.outcome.ms();
            stats.ran_ms = stats.ran_ms.saturating_add(ran);
            let sum = stats.by_check.entry(check.name.clone()).or_default();
            *sum = sum.saturating_add(ran);
        }
    }
    stats
}

impl State {
    fn task_time(&self, item: &Task, now_ms: u64) -> TaskTime {
        let end_ms = match item.state() {
            TaskState::Done | TaskState::Cancelled => item.state.stamp().hlc.wall_ms(),
            TaskState::Draft | TaskState::Open | TaskState::Active | TaskState::Review => now_ms,
        };
        let created_ms = item.created().wall_ms();
        let sessions: Vec<(u64, u64)> = self
            .sessions_of(item.id())
            .map(|session| {
                let ended = session.ended().map_or(now_ms, |ended| ended.at().wall_ms());
                (session.started().hlc.wall_ms(), ended)
            })
            .collect();
        let first_session = sessions.iter().map(|(started, _)| *started).min();
        let before_sessions_ms = first_session.unwrap_or(end_ms).saturating_sub(created_ms);

        let mut waiting = Vec::new();
        for comment in item.item().comments().values() {
            if comment.kind != CommentKind::Blocker
                || !matches!(
                    self.waits_on(comment),
                    WaitsOn::Principal(_) | WaitsOn::Owners
                )
            {
                continue;
            }
            let resolved = comment
                .resolved()
                .map_or(end_ms, |resolved| resolved.stamp.hlc.wall_ms())
                .min(end_ms);
            waiting.push((comment.at.wall_ms(), resolved));
        }
        // A principal's review waits from what made it the principal's turn: the submission, or
        // an agent's verdict, such as one at the round limit.
        let submitted = self
            .sessions_of(item.id())
            .filter_map(|session| session.ended())
            .filter(|ended| ended.reason == EndReason::Submitted)
            .map(|ended| ended.at().wall_ms());
        let by_agents = item
            .verdicts()
            .values()
            .filter(|review| !matches!(review.by, Actor::Principal(_)))
            .map(|review| review.stamp.hlc.wall_ms());
        let turns: Vec<u64> = submitted.chain(by_agents).collect();
        let mut by_principal: Vec<u64> = item
            .verdicts()
            .values()
            .filter(|review| matches!(review.by, Actor::Principal(_)))
            .map(|review| review.stamp.hlc.wall_ms())
            .collect();
        by_principal.sort_unstable();
        let waits_for_principal = item.state() == TaskState::Review
            && match self.review_status(item.id()) {
                Some(ReviewStatus::Awaiting { steps, .. }) => steps
                    .iter()
                    .all(|step| matches!(step, crate::policy::ReviewStep::Principal)),
                Some(ReviewStatus::RoundLimitReached { .. }) => true,
                Some(ReviewStatus::ChangesRequested)
                | Some(ReviewStatus::NotNeeded { .. })
                | Some(ReviewStatus::Approved { .. })
                | Some(ReviewStatus::Merged { .. })
                | None => false,
            };
        let open_review = waits_for_principal.then_some(now_ms);
        let mut previous = 0;
        for verdict in by_principal.iter().copied().chain(open_review) {
            let since = turns
                .iter()
                .copied()
                .filter(|turn| *turn >= previous && *turn <= verdict)
                .max();
            if let Some(since) = since {
                waiting.push((since, verdict));
            }
            previous = verdict;
        }

        let merged_ms = item.merges().map(|merge| merge.merged_at().wall_ms()).min();
        let approved_before = |until: u64| {
            item.verdicts()
                .values()
                .filter(|review| review.verdict == Verdict::Approve)
                .map(|review| review.stamp.hlc.wall_ms())
                .filter(|approved| *approved <= until)
                .max()
        };
        let approval_to_merge_ms = match merged_ms {
            Some(merged) => approved_before(merged).map(|approved| merged - approved),
            None if matches!(
                self.review_status(item.id()),
                Some(ReviewStatus::Approved { .. })
            ) =>
            {
                approved_before(now_ms).map(|approved| now_ms.saturating_sub(approved))
            }
            None => None,
        };
        TaskTime {
            before_sessions_ms,
            in_sessions_ms: union_ms(sessions),
            waiting_on_principal_ms: union_ms(waiting),
            approval_to_merge_ms,
        }
    }
}

/// The time covered by at least one of `spans`, each `(from, to)` in milliseconds.
fn union_ms(mut spans: Vec<(u64, u64)>) -> u64 {
    spans.sort_unstable();
    let mut covered = 0u64;
    let mut current: Option<(u64, u64)> = None;
    for (from, to) in spans {
        let to = to.max(from);
        current = match current {
            Some((start, end)) if from <= end => Some((start, end.max(to))),
            Some((start, end)) => {
                covered = covered.saturating_add(end - start);
                Some((from, to))
            }
            None => Some((from, to)),
        };
    }
    if let Some((start, end)) = current {
        covered = covered.saturating_add(end - start);
    }
    covered
}

fn duration_ms(session: &Session) -> u64 {
    let ended = session
        .ended()
        .map_or(session.started().hlc, |ended| ended.at());
    ended
        .wall_ms()
        .saturating_sub(session.started().hlc.wall_ms())
}
