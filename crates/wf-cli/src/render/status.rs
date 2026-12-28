use std::fmt::Write;

use super::text::*;
use crate::view::*;
use wf_core::id::HashId;

/// ``held: the workforce by @ada since 2026-11-30 14:02 (`wf resume` lifts it): the release is cut``.
pub fn hold_line(hold: &HoldView) -> String {
    let mut line = format!(
        "held: {} by {} since {} (`{}` lifts it)",
        hold.scope_name(),
        hold.by,
        short_time(hold.since),
        hold.resume_command()
    );
    if let Some(note) = &hold.note {
        line.push_str(&format!(": {note}"));
    }
    line
}

pub fn status(view: &StatusView) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "workforce \"{}\" {}", view.name, view.id);
    for target in &view.checkout_targets {
        let _ = writeln!(out, "target: {target}");
    }
    if let Some(parent) = &view.forked_from {
        let _ = writeln!(out, "forked from {parent}");
    }
    let _ = writeln!(out, "members: {}", view.members.join(", "));
    let _ = writeln!(
        out,
        "events: {}  heads: {}  pending: {}  agents: {}",
        crate::text::count(view.events as u64),
        view.heads,
        crate::text::count(view.pending as u64),
        view.agents
    );
    let devices: Vec<String> = view
        .devices
        .iter()
        .map(|device| match &device.presence {
            DevicePresence::ThisDevice => format!("{} (this)", device.name),
            DevicePresence::There {
                last_seen: Some(seen),
            } => format!("{} (seen {})", device.name, short_time(*seen)),
            DevicePresence::Gone {
                last_seen: Some(seen),
            } => format!("{} (gone, seen {})", device.name, short_time(*seen)),
            DevicePresence::Gone { last_seen: None } => format!("{} (gone)", device.name),
            DevicePresence::Removed { removal, .. } => format!("{} ({removal})", device.name),
            DevicePresence::Unknown | DevicePresence::There { last_seen: None } => {
                device.name.clone()
            }
        })
        .collect();
    let _ = writeln!(out, "devices: {}", devices.join(", "));
    let daemon = if view.daemon { "running" } else { "stopped" };
    let _ = writeln!(out, "daemon: {daemon}");
    for hold in &view.holds {
        let _ = writeln!(out, "{}", hold_line(hold));
    }
    let _ = writeln!(
        out,
        "sessions: {} live, {} parked",
        view.live_sessions, view.parked_sessions,
    );
    let _ = writeln!(
        out,
        "tasks: {} ready, {} in review, {} merging, {} archived",
        view.ready_tasks, view.review_tasks, view.merging_tasks, view.archived_tasks,
    );
    if !view.other_targets.is_empty() {
        let targets: Vec<String> = view
            .other_targets
            .iter()
            .map(|OtherTargetView { target, tasks }| {
                format!(
                    "{target} ({tasks} task{})",
                    if *tasks == 1 { "" } else { "s" }
                )
            })
            .collect();
        let _ = writeln!(out, "other targets: {}", targets.join(", "));
    }
    let _ = writeln!(out, "waiting on you: {}", view.waiting_on_you);
    for line in &view.after_failures {
        let _ = writeln!(out, "waits for you: {line}");
    }
    for line in &view.awaiting_commits {
        let _ = writeln!(out, "waiting: {line}");
    }
    for at_origin in &view.at_origin {
        let _ = writeln!(
            out,
            "#{} \"{}\" {}",
            at_origin.task.short(),
            at_origin.title,
            at_origin.pull_request.label()
        );
    }
    for failed in &view.cannot_merge {
        let _ = writeln!(
            out,
            "! #{} \"{}\" {}",
            failed.task.short(),
            failed.title,
            failed.what
        );
    }
    for target in view.unrelated_targets.iter().chain(&view.missing_targets) {
        let _ = writeln!(out, "! {target}");
    }
    for flag in &view.flagged {
        let _ = writeln!(out, "! {flag}");
    }
    if let Some(next) = &view.next {
        let _ = writeln!(out, "next: {next}");
    }
    if let Some(caches) = &view.caches {
        let _ = writeln!(
            out,
            "caches: {} of {}",
            bytesize::ByteSize::b(caches.used_bytes).display().si(),
            bytesize::ByteSize::b(caches.budget_bytes).display().si()
        );
    }
    if view.refolded {
        let _ = writeln!(out, "refolded from the log and wrote a fresh snapshot");
    }
    out
}

/// `a1b2c3 coder on #7ph6ds (live)  Title`. Pickers take plain text, so nothing is colored.
pub fn session_choice(session: &SessionView) -> String {
    format!(
        "{} {} on #{} ({})  {}",
        session.id.short(),
        session.agent,
        session.task.short(),
        session.status.label(),
        session.title
    )
}

pub fn session(detail: &SessionDetail) -> String {
    let SessionDetail {
        session,
        device,
        continues,
        because,
        scrubbed,
    } = detail;
    let mut out = format!(
        "session {} of {} on #{} {}\n",
        session.id.short(),
        session.agent,
        session.task.short(),
        session.title
    );
    let _ = writeln!(out, "  role     {}", session.role.name());
    let _ = writeln!(out, "  machine  {device}");
    if let Some(model) = &session.model {
        let _ = writeln!(out, "  model    {model}");
    }
    if let Some(continues) = continues {
        let _ = writeln!(
            out,
            "  continues the conversation of session {}",
            continues.short()
        );
    }
    let _ = writeln!(out, "  status   {}", session.status.label());
    let _ = writeln!(out, "  started  {}", short_time(session.started));
    if let SessionStatus::Ended { at, .. } = session.status {
        let _ = writeln!(out, "  ended    {}", short_time(at));
    }
    if let Some(commit) = &session.commit {
        let _ = writeln!(out, "  commit   {commit}");
    }
    if let Some(because) = because {
        let _ = writeln!(
            out,
            "  because  {}",
            indented(because, "           ").trim_start()
        );
    }
    if let Some(scrubbed) = scrubbed.as_ref().filter(|scrubbed| !scrubbed.is_empty()) {
        let counts: Vec<String> = scrubbed
            .iter()
            .map(|(kind, count)| format!("{count} × {kind}"))
            .collect();
        let _ = writeln!(out, "  scrubbed {}", counts.join(", "));
    }
    out
}

#[cfg(test)]
mod tests {
    use wf_core::id::HashId;
    use wf_core::lifecycle::OriginWait;

    use super::*;

    fn demo_status() -> StatusView {
        StatusView {
            name: "demo".to_string(),
            id: "abc".to_string(),
            members: vec!["@eulervoid (owner)".to_string()],
            agents: 1,
            events: 10,
            pending: 0,
            heads: 1,
            archived_tasks: 3,
            forked_from: None,
            devices: Vec::new(),
            daemon: true,
            holds: Vec::new(),
            ready_tasks: 6,
            review_tasks: 2,
            merging_tasks: 1,
            other_targets: Vec::new(),
            live_sessions: 2,
            parked_sessions: 0,
            after_failures: Vec::new(),
            waiting_on_you: 2,
            flagged: Vec::new(),
            next: None,
            refolded: false,
            caches: None,
            awaiting_commits: Vec::new(),
            at_origin: Vec::new(),
            cannot_merge: Vec::new(),
            unrelated_targets: Vec::new(),
            missing_targets: Vec::new(),
            checkout_targets: Vec::new(),
        }
    }

    #[test]
    fn status_prints_what_waits_on_the_principal_apart_from_items() {
        let view = demo_status();
        let output = status(&view);
        let lines: Vec<&str> = output.lines().collect();
        assert!(
            lines.contains(&"tasks: 6 ready, 2 in review, 1 merging, 3 archived"),
            "{output}"
        );
        assert!(lines.contains(&"waiting on you: 2"), "{output}");
        let items_line = lines
            .iter()
            .find(|line| line.starts_with("tasks:"))
            .unwrap();
        assert!(!items_line.contains("waiting"), "{output}");
    }

    #[test]
    fn status_says_what_waits_at_the_origin_with_the_pull_request() {
        let item = wf_core::id::TaskId::from_bytes([6; 32]);
        let pull_request = |waits_for, waits_on_you| crate::view::PullRequestView {
            url: "https://github.com/owner/repo/pull/12".to_string(),
            waits_for,
            waits_on_you,
            auto_merge_refused: None,
        };
        let view = StatusView {
            at_origin: vec![
                AtOriginView {
                    task: item,
                    title: "Feed sync".to_string(),
                    pull_request: pull_request(OriginWait::Origin, false),
                },
                AtOriginView {
                    task: item,
                    title: "Feed sync".to_string(),
                    pull_request: pull_request(OriginWait::FailingCheck, true),
                },
            ],
            ..demo_status()
        };
        let output = status(&view);
        let short = item.short();
        assert!(
            output.contains(&format!(
                "#{short} \"Feed sync\" waits at origin · https://github.com/owner/repo/pull/12\n"
            )),
            "{output}"
        );
        assert!(
            output.contains(&format!(
                "#{short} \"Feed sync\" waits at origin · a check failed · \
                 https://github.com/owner/repo/pull/12\n"
            )),
            "{output}"
        );
    }

    #[test]
    fn status_says_which_devices_are_gone_and_when_each_was_seen() {
        let at = crate::view::timestamp_ms(1_700_000_000_000);
        let seen = Some(at);
        let device = |name: &str, presence| DeviceStatus {
            name: name.to_string(),
            presence,
        };
        let view = StatusView {
            devices: vec![
                device("laptop", DevicePresence::ThisDevice),
                device("vm", DevicePresence::There { last_seen: seen }),
                device("server", DevicePresence::Gone { last_seen: seen }),
                device("pi", DevicePresence::Gone { last_seen: None }),
                device("box", DevicePresence::Unknown),
                device(
                    "lost",
                    DevicePresence::Removed {
                        removal: RemovalView {
                            removed_by: "@ada".to_string(),
                            void_events: 3,
                        },
                        at,
                    },
                ),
            ],
            ..demo_status()
        };
        let output = status(&view);
        let line = output
            .lines()
            .find(|line| line.starts_with("devices:"))
            .unwrap();
        let seen = short_time(at);
        assert_eq!(
            line,
            format!(
                "devices: laptop (this), vm (seen {seen}), server (gone, seen {seen}), pi (gone), box, \
                 lost (removed by @ada, 3 of its events are void)"
            )
        );
    }

    #[test]
    fn a_session_that_lost_its_claim_reads_as_words() {
        let at = crate::view::timestamp_ms(1_700_000_000_000);
        for (reason, label) in [
            (wf_core::session::EndReason::LeaseExpired, "lease expired"),
            (wf_core::session::EndReason::Outclaimed, "outclaimed"),
        ] {
            let view = SessionView {
                id: wf_core::id::SessionId::from_bytes([3; 32]),
                agent: "@ada/coder".to_string(),
                task: wf_core::id::TaskId::from_bytes([1; 32]),
                title: "Parse".to_string(),
                role: wf_core::session::SessionRole::Work,
                status: SessionStatus::Ended { reason, at },
                started: at,
                model: None,
                commit: None,
                steps: None,
            };
            assert!(session_choice(&view).contains(&format!("({label})")));
            let shown = session(&SessionDetail {
                session: view,
                device: "laptop".to_string(),
                continues: None,
                because: None,
                scrubbed: None,
            });
            assert!(shown.contains(&format!("  status   {label}\n")), "{shown}");
            assert!(shown.contains("  machine  laptop\n"), "{shown}");
            assert!(!shown.contains("scrubbed"), "{shown}");
        }
    }
}
