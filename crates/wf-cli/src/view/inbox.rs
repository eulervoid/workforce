//! `wf inbox`: what waits on the principal.

use serde::Serialize;
use wf_core::id::{ItemId, SessionId};
use wf_core::identity::DeviceKey;
use wf_core::inbox::{InboxEntry, InboxKind, permission_waits};
use wf_core::state::State;
use wf_core::target::TargetMove;
use wf_daemon::machine_config::Notice;
use wf_daemon::proto::HeldPermission;
use wf_daemon::{
    FaultNotice, MachineFaults, MergeProgress, Said, cannot_merge_notice, lost_push_notice,
    machine_fault_notices, missing_target_notice, push_not_on_origin_notice,
    rewritten_origin_notice, unrelated_target_notice,
};

#[derive(Serialize)]
pub struct InboxEntryView {
    pub kind: InboxKind,
    pub item: Option<ItemId>,
    pub session: Option<SessionId>,
    pub title: String,
    pub what: String,
    /// Permission requests only: why each decider of the machine passed it on, as `decider: why`.
    pub passed: Vec<String>,
    /// Pull requests that wait at the origin only: the pull request.
    pub url: Option<String>,
}

impl From<Notice> for InboxEntryView {
    fn from(notice: Notice) -> Self {
        let Notice {
            kind,
            item,
            title,
            what,
        } = notice;
        Self {
            kind,
            item,
            session: None,
            title,
            what,
            passed: Vec::new(),
            url: None,
        }
    }
}

/// What the daemon keeps that may wait on the principal: the permission requests it holds, what
/// is wrong with its machine, and where approved work is on its way to the target.
#[derive(Clone, Copy)]
pub struct DaemonKept<'a> {
    pub held: &'a [HeldPermission],
    pub machine_faults: &'a MachineFaults,
    pub merges: &'a [MergeProgress],
}

/// What waits on the principal of `own`: what the state says, and what the daemon keeps.
pub fn inbox_views(state: &State, own: DeviceKey, kept: DaemonKept) -> Vec<InboxEntryView> {
    let DaemonKept {
        held,
        machine_faults,
        merges,
    } = kept;
    let mut entries: Vec<InboxEntryView> = inbox_of(state, own)
        .into_iter()
        .map(|entry| InboxEntryView {
            kind: entry.waiting.kind(),
            item: Some(entry.item),
            session: None,
            title: state.inbox_title(entry.item),
            what: state.what_waits(&entry),
            passed: Vec::new(),
            url: None,
        })
        .collect();
    entries.extend(super::waiting_at_origin(state, merges).into_iter().map(
        |(item, pull_request)| InboxEntryView {
            kind: InboxKind::AtOrigin,
            item: Some(item.into()),
            session: None,
            title: state.inbox_title(item.into()),
            what: pull_request.what_waits(),
            passed: Vec::new(),
            url: Some(pull_request.url),
        },
    ));
    entries.extend(
        lost_pushes(state, own)
            .iter()
            .map(|push| lost_push_notice(state, push).into()),
    );
    entries.extend(
        machine_faults
            .pushes_not_on_origin
            .iter()
            .map(|push| push_not_on_origin_notice(push).into()),
    );
    entries.extend(held.iter().map(|request| {
        let session = state.session(request.session);
        InboxEntryView {
            kind: InboxKind::Permission,
            item: session.map(|session| session.task().into()),
            session: Some(request.session),
            title: session.map_or_else(String::new, |session| {
                state.inbox_title(session.task().into())
            }),
            what: permission_waits(
                session.map(|session| session.agent().name.as_str()),
                &request.what,
                request.session,
            ),
            passed: request.passed.clone(),
            url: None,
        }
    }));
    entries.extend(
        machine_faults
            .cannot_merge
            .iter()
            .map(|failed| cannot_merge_notice(state, failed, merges).into()),
    );
    entries.extend(
        machine_fault_notices(machine_faults)
            .into_iter()
            .map(|(title, notice)| notice.entry(title).into()),
    );
    entries.extend(
        machine_faults
            .missing_targets
            .iter()
            .map(|missing| missing_target_notice(state, missing).into()),
    );
    entries.extend(
        machine_faults
            .unrelated_targets
            .iter()
            .map(|unrelated| unrelated_target_notice(state, unrelated).into()),
    );
    entries.extend(
        machine_faults
            .rewritten_origins
            .iter()
            .map(|rewritten| rewritten_origin_notice(state, rewritten).into()),
    );
    entries
}

/// How many entries of [`inbox_views`] hold work up, without building them: all but mentions,
/// which are information (SPEC section 8).
pub fn waiting_on_you(state: &State, own: DeviceKey, kept: DaemonKept) -> usize {
    let waiting = inbox_of(state, own)
        .iter()
        .filter(|entry| entry.waiting.kind() != InboxKind::Mention)
        .count();
    waiting
        + super::waiting_at_origin(state, kept.merges).len()
        + lost_pushes(state, own).len()
        + kept.held.len()
        + kept.machine_faults.count()
}

/// What the state says waits on the principal of `own`: [`State::inbox`] for them.
pub fn inbox_of(state: &State, own: DeviceKey) -> Vec<InboxEntry> {
    state
        .principal_of(&own)
        .map_or_else(Vec::new, |principal| state.inbox(principal))
}

/// The pushes of the principal of `own` that lost a fork of the target.
pub fn lost_pushes(state: &State, own: DeviceKey) -> Vec<TargetMove> {
    state
        .principal_of(&own)
        .map_or_else(Vec::new, |principal| state.lost_pushes(principal))
}

/// What is wrong with the machine in paragraphs of markdown, with times as `when` tells them and
/// the error as code, broken into lines of at most `width` columns.
pub fn fault_paragraphs(
    notice: &FaultNotice,
    when: &dyn Fn(u64) -> String,
    width: usize,
) -> Vec<String> {
    let since = when(notice.since_ms);
    let said = match &notice.said {
        Said::Error(error) => {
            let options = textwrap::Options::new(width.max(1)).break_words(true);
            let lines = textwrap::wrap(error.trim(), options).join("\n");
            format!("Since {since}, it failed with:\n\n~~~~\n{lines}\n~~~~")
        }
        Said::Note(note) => format!("Since {since}: {}", note.trim()),
    };
    vec![
        format!("{}.", capitalized(&notice.todo)),
        format!("{}.", capitalized(&notice.next_try(when))),
        said,
    ]
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}
