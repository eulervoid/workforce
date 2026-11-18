//! Where approved work is on its way to the target branch, as the merge task of the daemon says.

use serde::Serialize;
use wf_core::id::ItemId;
use wf_core::item::{ItemEntry, ItemState};
use wf_core::lifecycle::OriginWait;
use wf_core::policy::MergeMode;
use wf_core::state::State;
use wf_daemon::{MergeProgress, MergeStep};

/// Where the approved work of an item is on its way to the target branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum MergingView {
    /// Waits for its turn: `behind` is the item merged or queued just before it, none when it is
    /// next.
    Queued { behind: Option<ItemId> },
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
        format!("{waits_for} at the origin: {}", self.url)
    }

    /// `waits at origin · a review is required · https://github.com/owner/repo/pull/12`.
    pub fn label(&self) -> String {
        match self.waits_for_label() {
            Some(waits_for) => format!("waits at origin · {waits_for} · {}", self.url),
            None => format!("waits at origin · {}", self.url),
        }
    }
}

/// The items in the merge, in the order they are merged, with where each is at `now_ms`. An item
/// the log has moved on from, merged or sent back while the daemon was asked, is left out.
pub fn merging_views(
    state: &State,
    merges: &[MergeProgress],
    now_ms: u64,
) -> Vec<(ItemId, MergingView)> {
    let auto_merge = state
        .policy()
        .is_some_and(|document| match document.policy.merge.mode {
            MergeMode::Origin { auto_merge, .. } => auto_merge,
            MergeMode::Local => false,
        });
    merges
        .iter()
        .filter(|merge| {
            matches!(state.item(merge.item), Some(ItemEntry::Live(live)) if live.state() == ItemState::Review)
        })
        .map(|merge| (merge.item, merging_view(&merge.step, now_ms, auto_merge)))
        .collect()
}

/// The items whose pull request at the origin waits for the principal.
pub fn waiting_at_origin(
    state: &State,
    merges: &[MergeProgress],
) -> Vec<(ItemId, PullRequestView)> {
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
    item: ItemId,
    now_ms: u64,
) -> Option<MergingView> {
    merging_views(state, merges, now_ms)
        .into_iter()
        .find_map(|(merging, view)| (merging == item).then_some(view))
}

/// `auto_merge` is whether the origin merges a pull request by itself once nothing holds it.
fn merging_view(step: &MergeStep, now_ms: u64, auto_merge: bool) -> MergingView {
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
        MergeStep::AtOrigin { url, waits_for } => MergingView::AtOrigin(PullRequestView {
            url: url.clone(),
            waits_for: *waits_for,
            waits_on_you: waits_for.on_principal(auto_merge),
        }),
    }
}
