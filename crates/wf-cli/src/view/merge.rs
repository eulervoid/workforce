//! Where approved work is on its way to the target branch, as the merge task of the daemon says.

use serde::Serialize;
use wf_core::id::TaskId;
use wf_core::item::{TaskEntry, TaskState};
use wf_core::lifecycle::OriginWait;
use wf_core::state::State;
use wf_daemon::{AutoMerge, MergeProgress, MergeStep};

/// Where the approved work of an item is on its way to the target branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum MergingView {
    /// Waits for its turn: `behind` is the item merged or queued just before it, none when it is
    /// next.
    Queued { behind: Option<TaskId> },
    /// The merge is made, claimed or written, around its checks.
    Merging,
    /// Its checks wait, for `for_ms`, for the checks of a submission to end.
    AwaitingChecks { for_ms: u64 },
    /// The check `check`, number `number` of `of`, runs on the merge, for `for_ms`.
    Checking {
        check: String,
        number: usize,
        of: usize,
        for_ms: u64,
    },
    /// The check `check`, which failed on the merge, runs on the target alone, for `for_ms`, to
    /// tell whether the failure is the work's fault.
    CheckingTarget { check: String, for_ms: u64 },
    /// In merge mode `origin`: its pull request is open at the origin, which merges it.
    AtOrigin(PullRequestView),
}

/// An open pull request at the origin, as the forge last told the daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PullRequestView {
    pub url: String,
    pub waits_for: OriginWait,
    /// Whether it waits for the principal, not for the origin to move on by itself.
    pub waits_on_you: bool,
    /// What the origin said when it refused to turn on auto-merge, which the policy asks for.
    pub auto_merge_refused: Option<String>,
}

impl PullRequestView {
    /// What it waits for, in a few words; nothing while the origin moves on by itself, as when
    /// its checks run.
    pub fn waits_for_label(&self) -> Option<&'static str> {
        match self.waits_for {
            OriginWait::Origin => None,
            OriginWait::Merge if self.waits_on_you => Some("ready to merge"),
            OriginWait::Merge => Some("merges by itself"),
            OriginWait::Review => Some("a review is required"),
            OriginWait::ChangesRequested => Some("changes were requested"),
            OriginWait::FailingCheck => Some("a check failed"),
            OriginWait::Behind => Some("its branch is behind the target"),
            OriginWait::Draft => Some("it is a draft"),
        }
    }

    /// What waits for the principal, as the inbox says it: `a review is required at the origin:
    /// https://github.com/owner/repo/pull/12`.
    pub fn what_waits(&self) -> String {
        let waits_for = self.waits_for_label().unwrap_or("it waits");
        match &self.auto_merge_refused {
            Some(why) => format!(
                "{waits_for} at the origin, which refused to turn on auto-merge, so it does not \
                 merge by itself: merge it there, or allow auto-merge for the repository, which wf \
                 turns on once it can: {}. The origin said: {why}",
                self.url
            ),
            None => format!("{waits_for} at the origin: {}", self.url),
        }
    }

    /// `waits at origin · a review is required · https://github.com/owner/repo/pull/12`.
    pub fn label(&self) -> String {
        let refused = self
            .auto_merge_refused
            .as_ref()
            .map(|_| "auto-merge refused");
        let parts: Vec<&str> = std::iter::once("waits at origin")
            .chain(self.waits_for_label())
            .chain(refused)
            .chain(std::iter::once(self.url.as_str()))
            .collect();
        parts.join(" · ")
    }
}

/// The items in the merge, in the order they are merged, with where each is at `now_ms`. An item
/// the log has moved on from, merged or sent back while the daemon was asked, is left out.
pub fn merging_views(
    state: &State,
    merges: &[MergeProgress],
    now_ms: u64,
) -> Vec<(TaskId, MergingView)> {
    merges
        .iter()
        .filter(|merge| {
            matches!(state.task(merge.item), Some(TaskEntry::Live(live)) if live.state() == TaskState::Review)
        })
        .map(|merge| (merge.item, merging_view(&merge.step, now_ms)))
        .collect()
}

/// The items whose pull request at the origin waits for the principal.
pub fn waiting_at_origin(
    state: &State,
    merges: &[MergeProgress],
) -> Vec<(TaskId, PullRequestView)> {
    merging_views(state, merges, 0)
        .into_iter()
        .filter_map(|(item, merging)| match merging {
            MergingView::AtOrigin(pull_request) if pull_request.waits_on_you => {
                Some((item, pull_request))
            }
            MergingView::AtOrigin(_)
            | MergingView::Queued { .. }
            | MergingView::Merging
            | MergingView::AwaitingChecks { .. }
            | MergingView::Checking { .. }
            | MergingView::CheckingTarget { .. } => None,
        })
        .collect()
}

/// Where `item` is in the merge, if it is in it.
pub fn merging(
    state: &State,
    merges: &[MergeProgress],
    item: TaskId,
    now_ms: u64,
) -> Option<MergingView> {
    merging_views(state, merges, now_ms)
        .into_iter()
        .find_map(|(merging, view)| (merging == item).then_some(view))
}

fn merging_view(step: &MergeStep, now_ms: u64) -> MergingView {
    let for_ms = |since_ms: u64| now_ms.saturating_sub(since_ms);
    match step {
        MergeStep::Queued { behind } => MergingView::Queued { behind: *behind },
        MergeStep::Merging => MergingView::Merging,
        MergeStep::AwaitingChecks { since_ms } => MergingView::AwaitingChecks {
            for_ms: for_ms(*since_ms),
        },
        MergeStep::Checking {
            check,
            number,
            of,
            since_ms,
        } => MergingView::Checking {
            check: check.to_string(),
            number: *number,
            of: *of,
            for_ms: for_ms(*since_ms),
        },
        MergeStep::CheckingTarget { check, since_ms } => MergingView::CheckingTarget {
            check: check.to_string(),
            for_ms: for_ms(*since_ms),
        },
        MergeStep::AtOrigin {
            url,
            waits_for,
            auto_merge,
        } => MergingView::AtOrigin(PullRequestView {
            url: url.clone(),
            waits_for: *waits_for,
            // As the origin has it, not as the policy asks: auto-merge that did not go on does not
            // merge it by itself, and one the origin refused waits on the principal.
            waits_on_you: match auto_merge {
                AutoMerge::On => waits_for.on_principal(true),
                AutoMerge::Off => waits_for.on_principal(false),
                AutoMerge::Refused { .. } => true,
            },
            auto_merge_refused: match auto_merge {
                AutoMerge::Refused { why } => Some(why.clone()),
                AutoMerge::On | AutoMerge::Off => None,
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_origin(waits_for: OriginWait, auto_merge: AutoMerge) -> PullRequestView {
        let step = MergeStep::AtOrigin {
            url: "https://github.com/owner/repo/pull/12".to_string(),
            waits_for,
            auto_merge,
        };
        let MergingView::AtOrigin(pull_request) = merging_view(&step, 0) else {
            panic!("at the origin");
        };
        pull_request
    }

    #[test]
    fn a_pull_request_merges_by_itself_only_while_auto_merge_is_on_at_the_origin() {
        let on = at_origin(OriginWait::Merge, AutoMerge::On);
        assert!(!on.waits_on_you);
        assert_eq!(on.waits_for_label(), Some("merges by itself"));
        // The policy asks for it, but it did not go on: it is ready, for the principal.
        let off = at_origin(OriginWait::Merge, AutoMerge::Off);
        assert!(off.waits_on_you);
        assert_eq!(off.waits_for_label(), Some("ready to merge"));
    }

    #[test]
    fn a_pull_request_whose_auto_merge_the_origin_refused_waits_on_the_principal() {
        let refused = AutoMerge::Refused {
            why: "Auto merge is not allowed for this repository".to_string(),
        };
        // Even while the origin's checks run, nothing merges it once they pass.
        let pull_request = at_origin(OriginWait::Origin, refused);
        assert!(pull_request.waits_on_you);
        assert_eq!(
            pull_request.label(),
            "waits at origin · auto-merge refused · https://github.com/owner/repo/pull/12"
        );
        let what = pull_request.what_waits();
        assert!(
            what.contains("refused to turn on auto-merge") && what.contains("not allowed"),
            "{what}"
        );
    }
}
