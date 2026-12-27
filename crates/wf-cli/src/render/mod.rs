//! Plain text output, rendered from the same views `--json` prints.

mod activity;
mod agent;
mod blame;
mod bundle;
mod item;
mod stats;
mod status;
mod table;
mod text;

pub use activity::{day_line, event_day, event_line, event_line_for};
pub use agent::{agent_detail, agent_detail_for};
pub use blame::{blame, blame_for, commit_origin};
pub use bundle::{bundle_choice, bundle_detail, bundle_detail_for, bundle_list};
pub(crate) use item::{bundle_state_icon, state_icon};
pub use item::{
    flag_detail_for, item_icon, item_icon_style, machine_notice_for, merging_label, search_hits,
    task_choice, task_detail, task_detail_for, task_groups, task_list,
};
pub use stats::{
    agent_figures, agent_stats, stats, stats_footnote, stats_summary, task_stats, task_stats_table,
};
pub use status::{hold_line, session, session_choice, status};
pub use table::{agents, devices, inbox, log, members, mentions, sessions};
pub(crate) use text::paint;
