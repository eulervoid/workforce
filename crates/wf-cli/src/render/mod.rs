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
    flag_detail_for, item_choice, item_detail, item_detail_for, item_groups, item_icon,
    item_icon_style, item_list, machine_notice_for, merging_label, search_hits,
};
pub use stats::{agent_stats, item_stats, item_stats_table, stats, this_week, usage_stats};
pub use status::{hold_line, session, session_choice, status};
pub use table::{agents, devices, inbox, log, members, mentions, sessions};
pub(crate) use text::paint;
