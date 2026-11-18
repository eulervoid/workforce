//! Where approved work is on its way to the target branch, as the merge task of the daemon says.

use serde::Serialize;
use wf_core::id::ItemId;
use wf_core::item::{ItemEntry, ItemState};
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
}

/// The items in the merge, in the order they are merged, with where each is at `now_ms`. An item
/// the log has moved on from, merged or sent back while the daemon was asked, is left out.
pub fn merging_views(
    state: &State,
    merges: &[MergeProgress],
    now_ms: u64,
) -> Vec<(ItemId, MergingView)> {
    merges
        .iter()
        .filter(|merge| {
            matches!(state.item(merge.item), Some(ItemEntry::Live(live)) if live.state() == ItemState::Review)
        })
        .map(|merge| (merge.item, merging_view(&merge.step, now_ms)))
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
    }
}
