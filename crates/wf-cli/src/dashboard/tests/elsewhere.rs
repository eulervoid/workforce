//! Dashboard tests: the transcript of a session of another device, read from the copy the daemon
//! keeps of it.

use super::support::*;
use crate::dashboard::app::App;
use crate::dashboard::snapshot::{Detail, Listing, Place, Snapshot, Sources, Wanted};
use jiff::tz::TimeZone;
use ratatui::crossterm::event::KeyCode;
use wf_core::event::{DeviceProfile, EventBody};
use wf_core::id::SessionId;
use wf_core::identity::DeviceSigner;
use wf_core::name::AgentName;
use wf_core::testing::{Fixture, create, define_agent, start_session};
use wf_daemon::proto::TranscriptCopy;

/// The app with the coder's session on the vm open.
fn coder_on_vm() -> (App, crate::dashboard::snapshot::SessionInfo) {
    let mut on_vm = snapshot();
    on_vm.working[0].place = Place::Elsewhere("vm".to_owned());
    let coder = on_vm.working[0].clone();
    let mut app = App::new(on_vm.clone(), TimeZone::UTC);
    app.resize(100, 20);
    open_through_item(&mut app, coder.id);
    on_vm.in_view = Some(session_in_view(coder.clone()));
    app.refresh(on_vm);
    assert_eq!(app.wanted().detail, Some(Detail::Session(coder.id)));
    (app, coder)
}

fn no_answer() -> TranscriptCopy {
    TranscriptCopy::NoAnswer {
        device: DeviceSigner::from_bytes(&[2; 32]).unwrap().key(),
        reason: "timed out".to_owned(),
    }
}

#[test]
fn the_transcript_of_another_device_is_fetched_and_shown() {
    let (mut app, coder) = coder_on_vm();
    app.copy_followed(coder.id, TranscriptCopy::Fetching);
    let fetching = screen(&mut app, 100, 20);
    assert!(
        fetching.contains("fetching the transcript from vm"),
        "{fetching}"
    );
    app.copy_followed(coder.id, TranscriptCopy::CaughtUp);
    app.transcribed(coder.id, &coder_transcript());
    let shown = screen(&mut app, 100, 20);
    assert!(
        shown.contains("The loader now defers parsing until the first access."),
        "{shown}"
    );
    assert!(!shown.contains("vm"), "{shown}");
}

#[test]
fn a_device_that_cannot_be_reached_is_said_under_what_was_fetched_before() {
    let (mut app, coder) = coder_on_vm();
    app.copy_followed(coder.id, no_answer());
    let nothing = screen(&mut app, 100, 20);
    assert!(
        nothing.contains(
            "vm did not answer (timed out), and nothing of the transcript was fetched before"
        ),
        "{nothing}"
    );
    app.transcribed(coder.id, &coder_transcript());
    let fetched = screen(&mut app, 100, 20);
    assert!(
        fetched.contains("The loader now defers parsing until the first access."),
        "{fetched}"
    );
    assert!(
        fetched.contains("vm did not answer (timed out); this is what was fetched before"),
        "{fetched}"
    );
    // Reached again: the transcript goes on without the warning.
    app.copy_followed(coder.id, TranscriptCopy::CaughtUp);
    assert!(!screen(&mut app, 100, 20).contains("did not answer"));
}

/// The workforce of `@ada`, whose device hosts a `coder` of theirs, and `@grace`, whose
/// device runs a session of a `coder` of their own, as the dashboard of ada's device takes it.
fn coders_of_two_members(wanted: Wanted) -> (Snapshot, SessionId) {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let hosts = |name: &str| {
        EventBody::DeviceProfile(DeviceProfile {
            name: name.to_owned(),
            hardware: String::new(),
            agents: [(AgentName::new("coder").unwrap(), 2)].into(),
            max_sessions: 2,
        })
    };
    fixture.apply(&mut state, 0, 1_000, define_agent("coder"));
    fixture.apply(&mut state, 0, 1_000, hosts("adas-laptop"));
    fixture.apply_as_member(&mut state, 1_000, define_agent("coder"));
    fixture.apply_as_member(&mut state, 1_000, hosts("graces-laptop"));
    let item = fixture
        .apply(&mut state, 0, 1_000, create("Parse config lazily"))
        .id()
        .into();
    let session = fixture
        .apply_as_member(&mut state, 2_000, start_session("coder", item))
        .id()
        .into();
    let graph = state.dependency_graph();
    let inbox = state.inbox(fixture.founder.key());
    let sources = Sources {
        removed_by: None,
        state: &state,
        graph: &graph,
        inbox: &inbox,
        detail_events: &[],
        comment_texts: &Default::default(),
        event: &|_| None,
        own: fixture.devices[0].key(),
        merges: &[],
        machine_faults: &Default::default(),
        now_ms: 3_000,
        detail_width: 80,
    };
    let taken = Snapshot::take(&sources, &[], &[], None, Vec::new(), wanted);
    (taken, session)
}

#[test]
fn a_session_of_another_member_shows_as_one_of_another_device_with_the_member_named() {
    let (now, session) = coders_of_two_members(Wanted::default());
    let mut app = App::new(now, TimeZone::UTC);
    app.resize(100, 20);
    let listed = screen(&mut app, 100, 20);
    assert!(listed.contains("◆ @grace/coder"), "{listed}");
    assert!(listed.contains("on graces-laptop"), "{listed}");

    let (opened, _) = coders_of_two_members(Wanted {
        detail: Some(Detail::Session(session)),
        ..Wanted::default()
    });
    open_through_item(&mut app, session);
    app.refresh(opened);
    app.copy_followed(session, TranscriptCopy::CaughtUp);
    app.transcribed(session, &coder_transcript());
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("◆ @grace/coder/"), "{shown}");
    assert!(
        shown.contains("The loader now defers parsing until the first access."),
        "{shown}"
    );
}

#[test]
fn an_agent_of_another_member_does_not_take_the_load_of_ones_own_agent_of_that_name() {
    let (agents, _) = coders_of_two_members(Wanted {
        listing: Some(Listing::Agents),
        ..Wanted::default()
    });
    let mut app = App::new(agents.clone(), TimeZone::UTC);
    press(&mut app, KeyCode::Char('3'));
    app.refresh(agents);
    let shown = screen(&mut app, 100, 20);
    let line = |start: &str| {
        shown
            .lines()
            .find(|line| line.contains(start))
            .unwrap_or_else(|| panic!("no {start:?}: {shown}"))
            .to_owned()
    };
    assert!(
        line("@grace/coder  ").contains("1 live · not here"),
        "{shown}"
    );
    assert!(line(" coder  ").contains("0/2 idle"), "{shown}");
}
