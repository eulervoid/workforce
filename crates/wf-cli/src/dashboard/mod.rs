//! The dashboard: plain `wf` at a terminal. It shows what waits on the principal, what runs and
//! what is stuck, and answers what waits.

mod act;
mod app;
mod diff;
mod draw;
mod draw_diff;
mod hint;
mod links;
mod models;
mod restart;
mod snapshot;
mod terminal;
mod transcript_lines;

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use ratatui::crossterm::event::{
    self, Event as TerminalEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind,
};
use wf_core::event::Event;
use wf_core::id::{CommentId, ItemId, SessionId, TaskId};
use wf_core::identity::{AgentId, DeviceKey, PrincipalKey};
use wf_core::remedy::Remedy;
use wf_daemon::proto::HeldPermission;

use self::app::{App, LogEntry, Models, Sideways, Tab, Unsent, Wheel};
use self::diff::{Changes, TaskWork, UncommittedFiles};
use self::models::AskedHarnesses;
use self::restart::{Executable, Mismatch};
use self::snapshot::{Detail, InView, Snapshot, Sources, Wanted};
use self::terminal::{Ending, Terminal};
use crate::commands::{DeviceDiff, TaskDiff};
use crate::daemon::StartedDaemon;
use crate::report::{Report, advised};
use crate::transcript::{Format, WideTables};
use crate::workspace::{self, Movable, Reconnect, Workspace};
use crate::{commands, render, transcript, view};

/// How often the daemon is asked for what is new.
const REFRESH_EVERY: Duration = Duration::from_millis(500);

/// How often the diff on screen is asked of the device of its session, which is a request over
/// the network rather than a read of a branch.
const ASK_DEVICE_EVERY: Duration = Duration::from_secs(3);

/// How many items the dashboard keeps the events of: those opened or touched by an event last.
const ITEMS_KEPT: usize = 64;

/// `started` is the daemon this command started for the dashboard, which it says it did.
pub fn run(
    workspace: &mut Workspace,
    open: Option<ItemId>,
    started: Option<StartedDaemon>,
) -> anyhow::Result<()> {
    let executable = Executable::start()?;
    let rebuilt = executable.path().to_path_buf();
    let mut terminal = Terminal::take_over()?;
    let result = event_loop(&mut terminal, workspace, open, started, executable);
    terminal.give_back();
    match result? {
        Exit::Quit => Ok(()),
        Exit::Signalled(ending) => Ok(ending.end()?),
        Exit::RunRebuilt => {
            // Only returns when the executable could not be run.
            let error = std::process::Command::new(rebuilt)
                .args(std::env::args_os().skip(1))
                .exec();
            Err(anyhow::Error::from(error).context("running the rebuilt wf"))
        }
    }
}

/// How the dashboard ended.
enum Exit {
    Quit,
    /// A signal asked it to end.
    Signalled(Ending),
    /// The daemon is a newer build: the executable that replaced this one takes over.
    RunRebuilt,
}

/// What an event from the terminal came to.
enum Handled {
    Quit,
    RunRebuilt,
    /// Something moved on screen: draw it again, and ask the workspace about what came into view.
    Moved,
    /// The workforce or the window changed: ask the workspace again, and draw.
    Changed,
    Ignored,
}

fn event_loop(
    terminal: &mut Terminal,
    workspace: &mut Workspace,
    open: Option<ItemId>,
    started: Option<StartedDaemon>,
    executable: Executable,
) -> anyhow::Result<Exit> {
    let mut app = App::new(Snapshot::default(), jiff::tz::TimeZone::system());
    let size = terminal.size()?;
    app.resize(size.width, size.height);
    if let Some(started) = started {
        app.did(started.to_string(), wf_store::now_ms());
    }
    let mut feed = Feed::new(workspace, &mut app, executable)?;
    if let Some(item) = open {
        let state = workspace.state();
        if let Some(bundle) = state.bundle_id(item) {
            app.open_bundle(bundle);
        } else if let Some(task) = state.task_id(item) {
            app.open_task(task);
        }
    }
    feed.read_transcripts(workspace, &mut app);
    feed.read_diff(workspace, &mut app);
    feed.read_work_at(workspace, &mut app);
    feed.read_changes(workspace, &mut app);
    if let Some(snapshot) = feed.snapshot(workspace, &mut app)? {
        app.refresh(snapshot);
    }
    let mut refreshed = Instant::now();
    let mut draw = true;
    loop {
        // Signals are looked at here, at the latest after the wait for the next refresh.
        if let Some(ending) = terminal.ending() {
            return Ok(Exit::Signalled(ending));
        }
        if feed.read_models(&mut app) {
            draw = true;
        }
        if draw {
            feed.wrap_log(&mut app);
            terminal.draw(|frame| draw::draw(frame, &mut app))?;
            draw = false;
        }
        // Wait for the terminal until the next refresh, then take in all it has queued before
        // drawing again, so a fast wheel does not queue up draws.
        let wanted = app.wanted();
        let mut changed = false;
        let mut wait = REFRESH_EVERY.saturating_sub(refreshed.elapsed());
        while event::poll(wait)? {
            wait = Duration::ZERO;
            match handle(event::read()?, &mut app, &mut feed, workspace, terminal)? {
                Handled::Quit => return Ok(Exit::Quit),
                Handled::RunRebuilt => return Ok(Exit::RunRebuilt),
                Handled::Moved => draw = true,
                Handled::Changed => changed = true,
                Handled::Ignored => {}
            }
        }
        if refreshed.elapsed() >= REFRESH_EVERY {
            refreshed = Instant::now();
            match feed.refresh_through_restart(workspace, &mut app) {
                Ok(Refreshed::Read) => app.refreshed(),
                Ok(Refreshed::RunRebuilt) => return Ok(Exit::RunRebuilt),
                Err(error) => {
                    // The clock goes on while there is nothing to read.
                    app.tick(wf_store::now_ms());
                    app.refresh_failed(&error);
                    draw = true;
                    continue;
                }
            }
        } else if !changed {
            let now_wanted = app.wanted();
            if now_wanted == wanted {
                // Scrolling within what is on screen needs nothing new from the workspace.
                continue;
            }
            if now_wanted.listing == wanted.listing {
                // A move of the selection needs only the detail it comes to.
                draw = true;
                feed.read_transcripts(workspace, &mut app);
                feed.read_diff(workspace, &mut app);
                feed.read_work_at(workspace, &mut app);
                feed.read_changes(workspace, &mut app);
                match feed.in_view(workspace, &app) {
                    Ok(in_view) => app.refresh_detail(in_view),
                    Err(error) => app.refresh_failed(&feed.unread(error)),
                }
                continue;
            }
        }
        draw = true;
        feed.read_transcripts(workspace, &mut app);
        feed.read_diff(workspace, &mut app);
        feed.read_work_at(workspace, &mut app);
        feed.read_changes(workspace, &mut app);
        match feed.snapshot(workspace, &mut app) {
            Ok(Some(snapshot)) => app.refresh(snapshot),
            Ok(None) => app.tick(wf_store::now_ms()),
            // What is on screen stays until a refresh gets through.
            Err(error) => app.refresh_failed(&feed.unread(error)),
        }
    }
}

fn handle(
    event: TerminalEvent,
    app: &mut App,
    feed: &mut Feed,
    workspace: &mut Workspace,
    terminal: &mut Terminal,
) -> anyhow::Result<Handled> {
    let effect = match event {
        TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => app.key(key),
        TerminalEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column,
            ..
        }) => {
            app.wheel(column, Wheel::Up);
            None
        }
        TerminalEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column,
            ..
        }) => {
            app.wheel(column, Wheel::Down);
            None
        }
        TerminalEvent::Mouse(MouseEvent {
            kind: kind @ (MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight),
            column,
            row,
            ..
        }) => {
            let towards = if kind == MouseEventKind::ScrollLeft {
                Sideways::Left
            } else {
                Sideways::Right
            };
            return Ok(if app.wheel_sideways(column, row, towards) {
                Handled::Moved
            } else {
                Handled::Ignored
            });
        }
        TerminalEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            ..
        }) => {
            app.press(column, row);
            None
        }
        TerminalEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column,
            row,
            ..
        }) => app.drag(column, row),
        TerminalEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..
        }) => {
            // What is copied is the selection as drawn, which the drags just before may have
            // moved without a frame since.
            terminal.draw(|frame| draw::draw(frame, app))?;
            app.release()
        }
        TerminalEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            ..
        }) => {
            return Ok(if app.hover(column, row) {
                Handled::Moved
            } else {
                Handled::Ignored
            });
        }
        TerminalEvent::FocusGained | TerminalEvent::FocusLost => {
            let focused = matches!(event, TerminalEvent::FocusGained);
            return Ok(if app.terminal_focus(focused) {
                Handled::Moved
            } else {
                Handled::Ignored
            });
        }
        TerminalEvent::Paste(text) => {
            return Ok(if app.paste(&text) {
                Handled::Moved
            } else {
                Handled::Ignored
            });
        }
        TerminalEvent::Resize(width, height) => {
            app.resize(width, height);
            return Ok(Handled::Changed);
        }
        TerminalEvent::Key(_) | TerminalEvent::Mouse(_) => return Ok(Handled::Ignored),
    };
    match effect {
        Some(effect) => {
            let unsent = effect.written_in_editor();
            let kept = unsent.as_ref().and_then(|unsent| app.unsent.remove(unsent));
            match act::carry_out(effect, kept.clone(), workspace, terminal) {
                Ok(act::Outcome::Quit) => return Ok(Handled::Quit),
                Ok(act::Outcome::Did(what)) => app.did(what, wf_store::now_ms()),
                Ok(act::Outcome::Changed { items, what }) => {
                    app.changed(&items, what, wf_store::now_ms());
                }
                Ok(act::Outcome::NotSent {
                    unsent,
                    kept,
                    error,
                }) => app.not_sent(unsent, kept, &why_not(error), wf_store::now_ms()),
                Ok(act::Outcome::Ask(prompt)) => app.ask(prompt),
                Ok(act::Outcome::Drafted {
                    item,
                    comment,
                    replacing,
                }) => app.drafted(item, comment, replacing),
                Ok(act::Outcome::Reviewed { item, what }) => {
                    app.reviewed(item);
                    app.did(what, wf_store::now_ms());
                }
                Ok(act::Outcome::ReviewFailed {
                    item,
                    posted,
                    changes,
                    error,
                }) => {
                    app.drafts_posted(item, posted);
                    let unsent = Unsent::Changes { item };
                    app.not_sent(unsent, changes.into(), &why_not(error), wf_store::now_ms());
                }
                Err(error) => {
                    // It did not come to writing anything.
                    if let (Some(unsent), Some(kept)) = (unsent, kept) {
                        app.unsent.insert(unsent, kept);
                    }
                    app.action_failed(&why_not(error), wf_store::now_ms());
                }
            }
            // Show what the action changed right away.
            match feed.refresh_through_restart(workspace, app) {
                Ok(Refreshed::Read) => app.refreshed(),
                Ok(Refreshed::RunRebuilt) => return Ok(Handled::RunRebuilt),
                Err(error) => app.refresh_failed(&error),
            }
            Ok(Handled::Changed)
        }
        None => Ok(Handled::Moved),
    }
}

/// Why an action failed: `error`, or that the daemon went away when the connection to it broke.
fn why_not(error: anyhow::Error) -> anyhow::Error {
    if workspace::connection_broke(&error) {
        anyhow!("the daemon went away before it answered")
    } else {
        error
    }
}

/// What the dashboard has read from the workforce so far.
struct Feed {
    /// How many events of the log were read: where the next refresh reads from.
    read: u64,
    stream: EventStream,
    /// The events kept to show the latest items and the agent on screen.
    kept: KeptEvents,
    /// The text of each comment, to search the items by.
    comment_texts: HashMap<CommentId, String>,
    /// The transcripts followed, by session.
    readers: HashMap<SessionId, transcript::Reader>,
    /// The repository the diffs are read from, once one was.
    git: Option<wf_vcs::GitCli>,
    /// What the snapshot on screen was taken from.
    taken: Option<Taken>,
    /// How the checkout's target stood when git was last asked.
    standing: Option<Standing>,
    /// When each diff was last asked of the device of its session.
    asked_devices: Asks,
    /// The harnesses asked for their models, which end with the dashboard.
    asked_harnesses: AskedHarnesses,
    /// When the agent repository of each diff on screen was last read.
    /// The executable as it was when the dashboard started.
    executable: Executable,
    /// Since when no daemon answers.
    away_since: Option<Instant>,
}

/// The events the dashboard keeps of the log, rather than the whole log: those of the items
/// opened or touched by an event last, and of the agent last opened. Each is read once, when it is
/// first wanted, and kept up with the new events from then on.
struct KeptEvents {
    /// By item, those that can show in its activity, in the order this machine applied them; the
    /// items opened or touched last are the most recently used.
    items: lru::LruCache<ItemId, Vec<Event>>,
    /// How many items are kept after a refresh.
    items_kept: usize,
    /// Those that defined or removed the agent.
    agent: Option<(AgentId, Vec<Event>)>,
}

impl KeptEvents {
    fn new(items_kept: usize) -> Self {
        Self {
            items: lru::LruCache::unbounded(),
            items_kept,
            agent: None,
        }
    }

    /// Keeps `events` of `items`, read for them from the log.
    fn keep(&mut self, state: &wf_core::state::State, items: &[ItemId], events: &[Event]) {
        for item in items {
            let of_item = events
                .iter()
                .filter(|event| state.can_be_activity_of(*item, event))
                .cloned()
                .collect();
            self.items.put(*item, of_item);
        }
    }

    /// Reads the events of those of `items` not kept yet, all in one read of the log, and makes
    /// them all the most recently used, the last of them the latest.
    fn read(&mut self, workspace: &Workspace, items: &[ItemId]) -> anyhow::Result<()> {
        let mut missing: Vec<ItemId> = items
            .iter()
            .filter(|item| !self.items.contains(item))
            .copied()
            .collect();
        missing.sort();
        missing.dedup();
        if !missing.is_empty() {
            let events = workspace.item_events(&missing)?;
            self.keep(workspace.state(), &missing, &events);
        }
        for item in items {
            self.items.promote(item);
        }
        Ok(())
    }

    /// Adds the `new` events to those kept that they concern, as `state` has it, unless they were
    /// read with them already.
    fn keep_up(&mut self, state: &wf_core::state::State, new: &[Event]) {
        for (item, events) in self.items.iter_mut() {
            extend_unread(events, new, |event| state.can_be_activity_of(*item, event));
        }
        if let Some((agent, events)) = &mut self.agent {
            extend_unread(events, new, |event| {
                state.agent_change(agent, event).is_some()
            });
        }
    }

    /// Lets go of the items used least recently, beyond those kept.
    fn trim(&mut self) {
        while self.items.len() > self.items_kept {
            self.items.pop_lru();
        }
    }

    /// The events of `item` kept; none if it is not.
    fn of(&self, item: ItemId) -> &[Event] {
        self.items.peek(&item).map_or(&[][..], Vec::as_slice)
    }

    /// The events `detail` shows: for an item or its diff, those that can show in the activity of
    /// the item; for an agent, those that defined or removed it; none for another. They are read
    /// from the workspace unless they are kept.
    fn of_detail(
        &mut self,
        workspace: &Workspace,
        detail: Option<&Detail>,
    ) -> anyhow::Result<&[Event]> {
        match detail {
            Some(Detail::Task(item) | Detail::Diff(item) | Detail::WorkAt { item, .. }) => {
                self.read(workspace, &[(*item).into()])?;
                Ok(self.of((*item).into()))
            }
            Some(Detail::Bundle(bundle)) => {
                self.read(workspace, &[(*bundle).into()])?;
                Ok(self.of((*bundle).into()))
            }
            Some(Detail::Agent(agent)) => {
                let kept = match self.agent.take() {
                    Some((kept, events)) if kept == *agent => (kept, events),
                    Some(_) | None => (agent.clone(), workspace.agent_events(agent)?),
                };
                Ok(&self.agent.insert(kept).1)
            }
            Some(Detail::Session(_) | Detail::Flag(_)) | None => Ok(&[]),
        }
    }
}

/// Adds to `events` those of `new` that are `concerned`, unless `events` has them: read after
/// `new` came in, `events` can end with some of them.
fn extend_unread(events: &mut Vec<Event>, new: &[Event], concerned: impl Fn(&Event) -> bool) {
    for event in new {
        if concerned(event) && !events.iter().rev().any(|kept| kept.id() == event.id()) {
            events.push(event.clone());
        }
    }
}

/// What came of a refresh.
enum Refreshed {
    Read,
    /// The daemon is a newer build, and the executable was rebuilt to speak to it.
    RunRebuilt,
}

/// When each item was last asked about, however that came out, so a device that cannot be reached
/// or an agent repository is not read on every tick.
struct Asks {
    every: Duration,
    at: HashMap<TaskId, Instant>,
}

impl Asks {
    fn new(every: Duration) -> Self {
        Self {
            every,
            at: HashMap::new(),
        }
    }

    fn due(&self, item: TaskId) -> bool {
        self.at
            .get(&item)
            .is_none_or(|asked| asked.elapsed() >= self.every)
    }

    fn asked(&mut self, item: TaskId) {
        self.at.insert(item, Instant::now());
    }

    /// The item is asked about again, whatever is held back.
    fn forget(&mut self, item: TaskId) {
        self.at.remove(&item);
    }
}

impl Feed {
    /// Reads the log so far, and hands the app its lines; of the events, only how many there were
    /// and the text of the comments are kept.
    fn new(workspace: &Workspace, app: &mut App, executable: Executable) -> anyhow::Result<Self> {
        let events = workspace.events()?;
        let mut stream = EventStream::new(app.log_width());
        app.logged(stream.add(
            workspace.state(),
            workspace.device_key(),
            &|_| &events,
            &events,
        ));
        Ok(Self {
            read: events.len() as u64,
            stream,
            kept: KeptEvents::new(ITEMS_KEPT),
            comment_texts: view::comment_texts(&events),
            readers: HashMap::new(),
            git: None,
            taken: None,
            standing: None,
            asked_devices: Asks::new(ASK_DEVICE_EVERY),
            asked_harnesses: AskedHarnesses::new(),
            executable,
            away_since: None,
        })
    }

    /// [`Feed::refresh`], and when the connection to the daemon broke because it restarted,
    /// connects again, on every refresh until the daemon answers. A newer daemon than this build
    /// is met by the rebuilt executable if there is one, and otherwise says which side to restart.
    fn refresh_through_restart(
        &mut self,
        workspace: &mut Workspace,
        app: &mut App,
    ) -> anyhow::Result<Refreshed> {
        let error = match self.refresh(workspace, app) {
            Ok(()) => {
                self.away_since = None;
                return Ok(Refreshed::Read);
            }
            Err(error) => error,
        };
        if !workspace::connection_broke(&error) {
            return Err(error);
        }
        let reconnected = workspace.reconnect();
        if !matches!(reconnected, Err(Reconnect::NoDaemon)) {
            self.away_since = None;
        }
        match reconnected {
            Ok(()) => self.refresh(workspace, app).map(|()| Refreshed::Read),
            Err(Reconnect::NoDaemon) => Err(self.away()),
            Err(Reconnect::Failed(error)) => Err(error),
            Err(Reconnect::Refused { daemon, client }) => {
                match restart::on_mismatch(daemon, client, self.executable.changed()) {
                    Mismatch::RunRebuilt => match app.unsent_work() {
                        None => Ok(Refreshed::RunRebuilt),
                        // It would be gone, and only the principal can say that it may.
                        Some(unsent) => Err(advised(
                            format!("wf was rebuilt and waits to restart, as that drops {unsent}"),
                            Remedy::new("press q to quit"),
                        )),
                    },
                    Mismatch::RestartDaemon => Err(advised(
                        format!(
                            "the daemon speaks protocol {daemon}, older than this build's {client}"
                        ),
                        Remedy::run("restart it", "wf daemon restart"),
                    )),
                    Mismatch::RebuildAndStart => Err(advised(
                        format!(
                            "the daemon speaks protocol {daemon}, newer than this build's {client}"
                        ),
                        Remedy::new("rebuild wf and start it again"),
                    )),
                }
            }
        }
    }

    /// What to say while no daemon answers, by how long none has.
    fn away(&mut self) -> anyhow::Error {
        let since = *self.away_since.get_or_insert_with(Instant::now);
        restart::while_away(since.elapsed())
    }

    /// Why what is on screen could not be read: `error`, or that no daemon answers when the
    /// connection to it broke. The next refresh connects again.
    fn unread(&mut self, error: anyhow::Error) -> anyhow::Error {
        if workspace::connection_broke(&error) {
            self.away()
        } else {
            error
        }
    }

    /// Wraps the log to the window again if that changed. The whole log is in the tab, so this
    /// waits until it is on screen.
    fn wrap_log(&mut self, app: &mut App) {
        if app.tab == Tab::Log
            && let Some(entries) = self.stream.wrap_to(app.log_width())
        {
            app.log_wrapped_again(entries);
        }
    }

    /// Asks the daemon for the new events, and for the state when there are some, and hands the
    /// app their lines and the moves back to `open` among them to warn of. Their lines and moves
    /// are read against the events of the items they are about: kept up with if they are kept,
    /// and otherwise read from the workspace, in one read for all of them.
    fn refresh(&mut self, workspace: &mut Workspace, app: &mut App) -> anyhow::Result<()> {
        let new = workspace.events_since(self.read)?;
        if new.is_empty() {
            return Ok(());
        }
        workspace.refresh()?;
        let state = workspace.state();
        self.comment_texts.extend(view::comment_texts(&new));
        self.kept.keep_up(state, &new);
        let touched: Vec<ItemId> = new
            .iter()
            .filter_map(|event| state.item_of(event))
            .collect();
        self.kept.read(workspace, &touched)?;
        // Counted once all that is read about them is there: a connection that breaks before
        // leaves them to the next refresh.
        self.read += new.len() as u64;
        let events_of = |item| self.kept.of(item);
        app.logged(
            self.stream
                .add(state, workspace.device_key(), &events_of, &new),
        );
        app.warn(snapshot::moves_back(&new, &events_of));
        self.kept.trim();
        Ok(())
    }

    /// Hands the app what was written to the transcripts of this machine's live sessions, and
    /// of the session on screen; those of other sessions are let go. The transcript of a session
    /// of another device is followed only while it is on screen, from the copy the daemon keeps.
    fn read_transcripts(&mut self, workspace: &Workspace, app: &mut App) {
        let own = workspace.device_key();
        let state = workspace.state();
        let mut sessions: Vec<SessionId> = state
            .live_sessions()
            .filter(|session| session.device() == own)
            .map(|session| session.id())
            .collect();
        if let Some(Detail::Session(session)) = app.wanted().detail
            && let Some(device) = state.session(session).map(|session| session.device())
        {
            if !sessions.contains(&session) {
                sessions.push(session);
            }
            if device != own {
                match workspace.follow_transcript(session) {
                    Ok(Some(copy)) => app.copy_followed(session, copy),
                    Ok(None) => {}
                    Err(error) => app.transcript_failed(&error),
                }
            }
        }
        self.readers.retain(|session, _| sessions.contains(session));
        app.keep_transcripts(&sessions);
        for session in sessions {
            let reader = match self.readers.entry(session) {
                std::collections::hash_map::Entry::Occupied(reader) => reader.into_mut(),
                std::collections::hash_map::Entry::Vacant(vacant) => {
                    let path = crate::session::transcript_path(workspace, session);
                    // The agent may not have written its transcript yet, nor the daemon fetched any
                    // of it: try again next time.
                    let Ok(reader) = transcript::Reader::open(&path) else {
                        continue;
                    };
                    vacant.insert(reader)
                }
            };
            match reader.read() {
                Ok(written) => {
                    app.transcribed(session, &written.entries);
                    if let Some(error) = written.malformed {
                        app.transcript_failed(&error);
                    }
                }
                Err(error) => app.transcript_failed(&error),
            }
        }
    }

    /// Hands the app what the harnesses asked for their models answered, and asks the one whose
    /// models are wanted now, without waiting for it. Whether that changed what is on screen.
    fn read_models(&mut self, app: &mut App) -> bool {
        let mut told = false;
        for (harness, models) in self.asked_harnesses.answers() {
            app.models_told(harness, models);
            told = true;
        }
        if let Some(harness) = app.harness_to_ask() {
            let models = match self.asked_harnesses.ask(harness.clone()) {
                Ok(()) => Models::Asked,
                Err(error) => Models::Failed(error.to_string()),
            };
            app.models_told(harness, models);
            told = true;
        }
        told
    }

    /// Hands the transcript on screen the diffs of the changed files opened in it, asked of the
    /// device of its session once when each is opened, or why they cannot be read.
    fn read_changes(&mut self, workspace: &Workspace, app: &mut App) {
        app.read_changes(|session, against, snapshot| {
            match commands::snapshot_changes(workspace, session, against, snapshot) {
                Err(error) if workspace::connection_broke(&error) => None,
                read => Some(read.map_err(|error| Report::of(&error).line())),
            }
        });
    }

    /// Hands the app the work at the comment on screen, asked of the device of its session once
    /// when it is opened, or why it cannot be read.
    fn read_work_at(&mut self, workspace: &Workspace, app: &mut App) {
        let Some(Detail::WorkAt { item, comment }) = app.wanted().detail else {
            return;
        };
        let Some(pane) = app.work_at.get_mut(&(item, comment)) else {
            return;
        };
        if pane.work().is_some() {
            return;
        }
        let read = match commands::comment_work(workspace, item, comment) {
            Ok(Some(work)) => Ok(TaskWork {
                commit: work.head,
                changes: Changes::Files(wf_vcs::diff::parse(&work.committed)),
                uncommitted: work.uncommitted.as_ref().map(UncommittedFiles::read),
            }),
            Ok(None) => Err(format!(
                "comment {} shows no work",
                wf_core::id::HashId::short(&comment)
            )),
            // Read once the daemon is back.
            Err(error) if workspace::connection_broke(&error) => return,
            Err(error) => Err(Report::of(&error).line()),
        };
        pane.read(read);
    }

    /// Hands the app the work of the item whose diff is on screen, when its branch moved since
    /// it was last read, or why it cannot be read.
    fn read_diff(&mut self, workspace: &Workspace, app: &mut App) {
        let Some(Detail::Diff(item)) = app.wanted().detail else {
            return;
        };
        let Some(pane) = app.diffs.get_mut(&item) else {
            return;
        };
        if !self.asked_devices.due(item) {
            return;
        }
        let mut read = || -> anyhow::Result<()> {
            let git = match &self.git {
                Some(git) => git,
                None => self.git.insert(workspace.repository()?),
            };
            let now_ms = wf_store::now_ms();
            match commands::task_diff(workspace, git, item, pane.work_at())? {
                TaskDiff::Local(work) => {
                    self.asked_devices.forget(item);
                    let commit = work.shown();
                    // A session working here has its uncommitted part in its latest snapshot.
                    let snapshot = match &work {
                        wf_vcs::Work::Unmerged { .. } => commands::snapshot_here(workspace, item)?,
                        wf_vcs::Work::Merged { .. } => None,
                    };
                    let at = wf_net::WorkAt {
                        head: commit,
                        snapshot,
                    };
                    if pane.work_at() == Some(at) && pane.device().is_none() {
                        // Neither the head nor the snapshot moved.
                        return Ok(());
                    }
                    let changes = if git.has_commits(&work)? {
                        Changes::Files(git.file_diffs(&work)?)
                    } else {
                        Changes::NoCommits
                    };
                    let uncommitted = match snapshot {
                        Some(snapshot) => Some(UncommittedFiles::read(
                            &commands::uncommitted_here(workspace, item, commit, snapshot)?,
                        )),
                        None => None,
                    };
                    pane.read(Ok(TaskWork {
                        commit,
                        changes,
                        uncommitted,
                    }));
                }
                TaskDiff::Device { device, diff } => {
                    self.asked_devices.asked(item);
                    match diff {
                        DeviceDiff::Work(work) => {
                            let changes = Changes::Files(wf_vcs::diff::parse(&work.committed));
                            let work = TaskWork {
                                commit: work.head,
                                changes,
                                uncommitted: work.uncommitted.as_ref().map(UncommittedFiles::read),
                            };
                            pane.read_from_device(device, work, now_ms);
                        }
                        DeviceDiff::Unchanged => pane.device_unchanged(device, now_ms),
                        DeviceDiff::NoAnswer(reason) => {
                            pane.device_did_not_answer(device, reason);
                        }
                    }
                }
            }
            Ok(())
        };
        match read() {
            Ok(()) => {}
            // The diff on screen stays, and is read again once the daemon is back.
            Err(error) if workspace::connection_broke(&error) => {}
            Err(error) => pane.read(Err(Report::of(&error).line())),
        }
    }

    /// Takes the snapshot, unless nothing it is taken from changed since the last one: the same
    /// events, permission requests, machine faults, devices heard from, merges and wanted, or the minute. Then only the
    /// clock moves, and `None` says to keep the snapshot on screen.
    fn snapshot(
        &mut self,
        workspace: &Workspace,
        app: &mut App,
    ) -> anyhow::Result<Option<Snapshot>> {
        let now_ms = wf_store::now_ms();
        let checkout_targets = self.follow_targets(workspace, app, now_ms);
        let taken = Taken {
            minute: now_ms / MINUTE_MS,
            events: self.read,
            held: workspace.held_permissions()?,
            machine_faults: workspace.machine_faults()?,
            removed_by: workspace.removed_by(),
            awaited: workspace.awaited_commits()?,
            presence: workspace.presence()?,
            merges: workspace.merges()?,
            checkout_targets,
            wanted: app.wanted(),
            detail_width: app.detail_width(),
        };
        if self.taken.as_ref() == Some(&taken) {
            return Ok(None);
        }
        let detail_events = self
            .kept
            .of_detail(workspace, taken.wanted.detail.as_ref())?;
        let state = workspace.state();
        let graph = state.dependency_graph();
        let inbox = state.inbox(workspace.principal());
        let sources = Sources {
            state,
            graph: &graph,
            inbox: &inbox,
            detail_events,
            comment_texts: &self.comment_texts,
            event: &|id| workspace.event(&id).ok().flatten(),
            own: workspace.device_key(),
            merges: &taken.merges,
            machine_faults: &taken.machine_faults,
            removed_by: taken.removed_by,
            now_ms,
            detail_width: taken.detail_width,
        };
        let snapshot = Snapshot::take(
            &sources,
            &taken.held,
            &taken.awaited,
            taken.presence.as_ref(),
            taken.checkout_targets.clone(),
            taken.wanted.clone(),
        );
        self.taken = Some(taken);
        Ok(Some(snapshot))
    }

    /// How the targets of the principal's checkout stand against wf's, after the checkout was
    /// fast-forwarded to the work merged there, which the app says. The fast-forward is tried when
    /// a standing changes, not on every refresh while uncommitted changes keep one from moving.
    fn follow_targets(
        &mut self,
        workspace: &Workspace,
        app: &mut App,
        now_ms: u64,
    ) -> Vec<view::CheckoutTarget> {
        let standing = self.checkout_targets(workspace);
        let shown = self.taken.as_ref().map(|taken| &taken.checkout_targets);
        if standing.is_empty() || Some(&standing) == shown {
            return standing;
        }
        let (mut moved, mut apart) = (Vec::new(), Vec::new());
        for followed in workspace.follow_targets(Movable::Checkout) {
            match followed {
                view::TargetFollowed::Moved(target) => moved.push(target.to_string()),
                view::TargetFollowed::Apart(target) => apart.push(target),
            }
        }
        if !moved.is_empty() {
            app.did(moved.join("; "), now_ms);
        }
        apart
    }

    /// [`Workspace::checkout_targets`], asked of git again only once new events came in or a
    /// target moved in the checkout or in wf's repository: not for a key that only changes what
    /// is on screen.
    fn checkout_targets(&mut self, workspace: &Workspace) -> Vec<view::CheckoutTarget> {
        let events = self.read;
        let tips = workspace.target_tips();
        match &self.standing {
            Some(standing) if standing.events == events && standing.tips == tips => {
                standing.targets.clone()
            }
            Some(_) | None => {
                let targets = workspace.checkout_targets();
                self.standing = Some(Standing {
                    events,
                    tips,
                    targets: targets.clone(),
                });
                targets
            }
        }
    }

    /// What the detail on screen shows, read against what the snapshot on screen flags.
    fn in_view(&mut self, workspace: &Workspace, app: &App) -> anyhow::Result<Option<InView>> {
        let wanted = app.wanted();
        // The snapshot on screen is taken to show this detail from now on. Until it is read, there
        // is none, so that the next refresh takes one when reading it fails.
        let taken = self.taken.take().map(|taken| Taken {
            wanted: wanted.clone(),
            ..taken
        });
        let Some(detail) = wanted.detail else {
            self.taken = taken;
            return Ok(None);
        };
        let detail_events = self.kept.of_detail(workspace, Some(&detail))?;
        let merges = workspace.merges()?;
        let machine_faults = workspace.machine_faults()?;
        let state = workspace.state();
        let graph = state.dependency_graph();
        let inbox = state.inbox(workspace.principal());
        let sources = Sources {
            state,
            graph: &graph,
            inbox: &inbox,
            detail_events,
            comment_texts: &HashMap::new(),
            event: &|_| None,
            own: workspace.device_key(),
            merges: &merges,
            machine_faults: &machine_faults,
            removed_by: workspace.removed_by(),
            now_ms: wf_store::now_ms(),
            detail_width: app.detail_width(),
        };
        let in_view = InView::take(&sources, &app.snapshot.flagged, detail);
        self.taken = taken;
        Ok(in_view)
    }
}

const MINUTE_MS: u64 = 60_000;

/// How the checkout's targets stood, and what they were asked at.
struct Standing {
    /// How many events the log had.
    events: u64,
    tips: Vec<wf_vcs::TargetTips>,
    targets: Vec<view::CheckoutTarget>,
}

/// What the last snapshot was taken from.
#[derive(PartialEq)]
struct Taken {
    /// The minute the snapshot was taken in: the ages and stats in it are worded in minutes at
    /// the finest, so they go stale when it turns.
    minute: u64,
    /// How many events the log had.
    events: u64,
    held: Vec<HeldPermission>,
    machine_faults: wf_daemon::MachineFaults,
    removed_by: Option<PrincipalKey>,
    awaited: Vec<wf_core::commits::AwaitedCommit>,
    presence: Option<wf_core::claims::Presence>,
    /// What the merge task did; the time a check runs is worded in minutes, so `minute` keeps it
    /// fresh.
    merges: Vec<wf_daemon::MergeProgress>,
    checkout_targets: Vec<view::CheckoutTarget>,
    wanted: Wanted,
    detail_width: u16,
}

/// The entries of the event stream, kept to wrap them again when the window changes.
struct EventStream {
    entries: Vec<view::EventLineView>,
    /// How many columns the lines handed to the Log tab are wrapped to.
    width: usize,
}

impl EventStream {
    fn new(width: usize) -> Self {
        Self {
            entries: Vec::new(),
            width,
        }
    }

    /// Takes in what the `new` events did, read against the events of their items; returns it as
    /// `wf log --follow` prints it.
    fn add<'a>(
        &mut self,
        state: &wf_core::state::State,
        own: DeviceKey,
        item_events: &dyn Fn(ItemId) -> &'a [Event],
        new: &[Event],
    ) -> Vec<LogEntry> {
        let entries = view::event_lines(state, own, item_events, new);
        let wrapped = wrapped(&entries, self.width);
        self.entries.extend(entries);
        wrapped
    }

    /// Every entry, wrapped to `width`; `None` when they are already.
    fn wrap_to(&mut self, width: usize) -> Option<Vec<LogEntry>> {
        if self.width == width {
            return None;
        }
        self.width = width;
        Some(wrapped(&self.entries, width))
    }
}

/// `entries` as `wf log --follow` prints them, for a Log tab with `width` columns for text.
fn wrapped(entries: &[view::EventLineView], width: usize) -> Vec<LogEntry> {
    // Not so wide that prose is hard to read.
    let width = Some(width.min(100));
    entries
        .iter()
        .map(|line| {
            LogEntry::new(
                render::event_day(line),
                render::event_line_for(line, width, Format::Styled(WideTables::Wrapped)),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests;
