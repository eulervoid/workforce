//! The task of a running session: prompts the harness turn after turn, parks it while its
//! item waits, and ends it when nobody else does.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use wf_core::id::{HashId, SessionId};
use wf_core::lifecycle::{Finish, Interruption, Resume, SessionEnd, TurnOutcome};
use wf_core::session::{CommitId, HarnessFault, MachineFault, SessionRole};
use wf_core::state::State;
use wf_core::told::Told;
use wf_harness::{
    AgentSessionId, BackgroundKind, BackgroundWork, Conversation, Launch, Opening, Protocol,
    Settled,
};
use wf_scrub::Scrubber;
use wf_vcs::{ImportMode, StoppedRebase};

use super::brief::{Prompt, after_turn, brief, restarted, resumed, untold_at_submission};
use super::resume::AgentSessionRecord;
use super::snapshots::SnapshotPoint;
use super::start::sandboxed;
use super::{
    Begin, CANCEL_GRACE, End, GRACE, Run, SILENCE_LIMIT, START_TIMEOUT, SetUp, Stop, blocking,
};
use crate::faults::Faults;
use crate::machine_config::SandboxConfig;
use crate::proto::EndAnswer;
use crate::{Daemon, Loaded};

/// The task of one session: sets a new one up, runs the harness, and ends the session if nobody
/// else does.
pub(super) async fn run_session(
    daemon: Arc<Daemon>,
    loaded: Arc<Loaded>,
    run: Run,
    mut stopped: mpsc::UnboundedReceiver<Stop>,
) {
    let end = match daemon.set_up(&loaded, &run, &mut stopped).await {
        SetUp::Ready => drive(&daemon, &loaded, &run, &mut stopped).await,
        SetUp::Stopped => End::Over,
        SetUp::Failed(interruption) => End::Interrupt(interruption),
    };
    // The session stays among the runners until its end is written, so that it is not resumed
    // while its end is tried again.
    let loaded = match end {
        End::Interrupt(interruption) => interrupt(&daemon, loaded, &run, interruption).await,
        End::Over => loaded,
    };
    daemon.runners.stop(run.session, Stop::Now);
    daemon.held.forget(run.session);
    daemon.callers.revoke(run.session);
    daemon.scrubbers.close(run.session);
    daemon.submissions.clear(run.session);
    // A session that is still live was only stopped, as when the daemon halts.
    let session = run.session;
    let ended = daemon.snapshot(&loaded).await.ok().and_then(|state| {
        let ended = state.session(session)?;
        let times = (ended.started().hlc.wall_ms(), ended.ended()?.at().wall_ms());
        Some((times, daemon.live_places(&state, run.workforce)))
    });
    if let Some(((started_ms, ended_ms), spared)) = ended {
        // The harness's process group is gone with it; what left the group is not, and nothing
        // may run on for a session that ended, or write into its directory.
        let place =
            crate::processes::Place::new(&run.directory, at_ms(started_ms), Some(at_ms(ended_ms)));
        crate::processes::stop_session(run.workforce, run.session, place, spared).await;
        // The harness has closed, so the transcript is whole.
        daemon
            .count_usage(run.workforce, &loaded, run.session)
            .await;
        daemon
            .discard_session_directory(run.workforce, run.item, run.session, run.role)
            .await;
        daemon.keep_caches_in_budget(run.workforce, &loaded).await;
    }
}

/// The time `ms` milliseconds after the epoch, as the log gives when a session started or ended.
pub(super) fn at_ms(ms: u64) -> Timestamp {
    i64::try_from(ms)
        .ok()
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
        .unwrap_or(Timestamp::MAX)
}

/// How long to wait before trying again to end a session whose end could not be written.
const RETRY_END: Duration = Duration::from_secs(30);

/// Ends the session with `interruption`. An end that cannot be written, as on a full disk, is
/// tried again until it is or the daemon halts, so the session does not stay live without a
/// harness; one refused for any other reason is not. Returns the workforce as it was loaded
/// last, since a store that failed a write may have been opened again.
async fn interrupt(
    daemon: &Arc<Daemon>,
    mut loaded: Arc<Loaded>,
    run: &Run,
    interruption: Interruption,
) -> Arc<Loaded> {
    let mut reported = false;
    loop {
        let ended = daemon
            .finish_session(
                run.workforce,
                &loaded,
                run.session,
                SessionEnd::Interruption(interruption.clone()),
            )
            .await;
        let Err(error) = ended else {
            return loaded;
        };
        if !error.is_failed_write() {
            tracing::warn!(
                "could not end session {}: {}",
                run.session,
                wf_core::error_chain(&error)
            );
            return loaded;
        }
        if !reported {
            tracing::warn!(
                "could not end session {}, trying again every {}: {}",
                run.session,
                humantime::format_duration(RETRY_END),
                wf_core::error_chain(&error)
            );
            reported = true;
        }
        tokio::select! {
            () = tokio::time::sleep(RETRY_END) => {}
            () = daemon.until_halted() => return loaded,
        }
        // A store that failed a write may have been closed and opened again.
        if let Ok(reopened) = daemon.workforce(run.workforce).await {
            loaded = reopened;
        }
    }
}

async fn drive(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    run: &Run,
    stopped: &mut mpsc::UnboundedReceiver<Stop>,
) -> End {
    let transcript = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&run.transcript)
    {
        Ok(transcript) => transcript,
        Err(error) => return transcript_failed(&daemon.faults, &run.transcript, &error),
    };
    let mut path =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    if let Some(directory) = daemon.bin_dir() {
        path.insert(0, directory);
    }
    let path = std::env::join_paths(path).unwrap_or_default();
    // What the agent's `wf` presents to the daemon, so it acts as the session and nothing else.
    let token = daemon.callers.issue(run.workforce, run.session);
    let mut agent = run
        .command
        .clone()
        .env(crate::caller::SESSION_VARIABLE, run.session.to_string())
        .env(crate::caller::SESSION_TOKEN_VARIABLE, token.to_string())
        .env(crate::caller::WORKFORCE_VARIABLE, run.workforce.to_string())
        .env(
            crate::data_dir::DATA_DIR_VARIABLE,
            daemon.launch.data_dir.root().to_string_lossy(),
        )
        .env(
            crate::data_dir::DAEMON_SOCKET_VARIABLE,
            daemon.launch.socket.to_string_lossy(),
        )
        .env("PATH", path.to_string_lossy());
    for (name, value) in &run.git_environment {
        agent = agent.env(name, value);
    }
    let agent = match sandboxed(daemon, run, agent) {
        Ok(agent) => agent,
        Err(problem) => {
            tracing::warn!(
                "could not sandbox {} for session {}: {problem}",
                run.agent,
                run.session
            );
            return failed(format!("the sandbox could not be set up: {problem}"));
        }
    };
    let agent = crate::environment::confine(
        agent,
        &run.environment,
        crate::environment::daemon_variables(),
    );
    let opening = match &run.begin {
        Begin::New(_) => Opening::New,
        Begin::Resume(record) => Opening::Resume(AgentSessionId(record.id.clone())),
    };
    let opened = {
        let (daemon, session) = (Arc::clone(daemon), run.session);
        let (config, git) = (run.machine_config.clone(), run.git.clone());
        blocking(move || daemon.scrubbers.open(session, &config, &token, &git)).await
    };
    let scrubber = match opened {
        Ok(scrubber) => scrubber,
        Err(error) => return failed(wf_core::error_chain(&error)),
    };
    let start = Conversation::start(Launch {
        agent,
        protocol: run.protocol,
        opening,
        model: run.model.clone(),
        directory: run.directory.clone(),
        permissions: Arc::clone(&run.permissions),
        transcript,
        scrubber: Arc::clone(&scrubber),
        silence_limit: SILENCE_LIMIT,
    });
    // A harness that waits on a login or hangs at start can still be stopped; giving up the
    // start stops it.
    let started = tokio::select! {
        started = start => started,
        Some(_) = stopped.recv() => return End::Over,
        () = tokio::time::sleep(START_TIMEOUT) => {
            return harness_fault(daemon, run, HarnessFault::Unreachable, format!(
                "{} did not start within {}",
                run.harness,
                humantime::format_duration(START_TIMEOUT)
            ));
        }
    };
    let mut conversation = match started {
        Ok(conversation) => conversation,
        Err(error) if error.needs_login() => {
            return login_lapsed(daemon, run, &error);
        }
        Err(error) if error.usage_limit(Timestamp::now()).is_some() => {
            return usage_limit(daemon, run, &error);
        }
        // The agent could not take the conversation up again: the session ends as any session an
        // earlier daemon left behind.
        Err(error) if matches!(run.begin, Begin::Resume(_)) => {
            tracing::info!(
                "session {}: {} could not resume it: {}",
                run.session,
                run.agent,
                wf_core::error_chain(&error)
            );
            return End::Interrupt(Interruption::Interrupted);
        }
        Err(wf_harness::Error::Transcript(error)) => {
            return transcript_failed(&daemon.faults, &run.transcript, &error);
        }
        // wf's choice of version is at fault, not the harness, which v1 may still reach.
        Err(error) if error.misunderstood() && run.protocol == Protocol::V2 => {
            return misunderstood(run, "did not start", &error);
        }
        // The agent's own config is at fault, not the machine.
        Err(error @ wf_harness::Error::UnknownModel { .. }) => {
            return failed(format!(
                "{} did not start: {}",
                run.agent,
                wf_core::error_chain(&error)
            ));
        }
        Err(
            error @ (wf_harness::Error::Protocol(_)
            | wf_harness::Error::Panicked
            | wf_harness::Error::ExitedBeforeOpen
            | wf_harness::Error::Killed
            | wf_harness::Error::Ended
            | wf_harness::Error::Silent(_)
            | wf_harness::Error::CannotResume),
        ) => {
            let report = wf_core::error_chain(&error);
            tracing::warn!(
                "could not start {} for session {}: {report}",
                run.agent,
                run.session
            );
            return harness_fault(
                daemon,
                run,
                HarnessFault::Unreachable,
                format!("{} did not start: {report}", run.harness),
            );
        }
    };
    tracing::info!(
        "session {}: {} speaks ACP {}",
        run.session.short(),
        run.harness,
        conversation.protocol()
    );
    let record = AgentSessionRecord {
        id: conversation.session().0.clone(),
        prompted_ms: match &run.begin {
            Begin::New(_) => None,
            Begin::Resume(record) => record.prompted_ms,
        },
        // An agent that does not report its options again on a resume runs the model it ran.
        model: conversation
            .model()
            .map(str::to_string)
            .or_else(|| match &run.begin {
                Begin::New(_) => None,
                Begin::Resume(record) => record.model.clone(),
            }),
        told: match &run.begin {
            Begin::New(_) => Some(BTreeSet::new()),
            Begin::Resume(record) => record.told.clone(),
        },
        told_body: match &run.begin {
            Begin::New(_) => None,
            Begin::Resume(record) => record.told_body,
        },
        protocol: Some(conversation.protocol()),
    };
    let told = told_so_far(daemon, loaded, run.session, &record).await;
    let prompted_ms = record.prompted_ms;
    // Without the record, a restart could not resume the session.
    if let Err(error) =
        daemon
            .records
            .open(run.session, run.agent_session.clone(), record, told.clone())
    {
        let _ = conversation.close().await;
        return not_kept(&daemon.faults, &run.agent_session, &error);
    }
    let end = turns(
        daemon,
        loaded,
        run,
        stopped,
        &mut conversation,
        &scrubber,
        prompted_ms,
        &told,
    )
    .await;
    daemon.records.close(run.session);
    let _ = conversation.close().await;
    end
}

#[expect(clippy::too_many_arguments)]
async fn turns(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    run: &Run,
    stopped: &mut mpsc::UnboundedReceiver<Stop>,
    conversation: &mut Conversation,
    scrubber: &Scrubber,
    prompted_ms: Option<u64>,
    told: &Told,
) -> End {
    let protocol = conversation.protocol();
    // A resumed session's time counts from the resume: how long the daemon was down is unknown.
    let mut deadline = run.max_duration.map(|duration| Instant::now() + duration);
    let mut prompt =
        match first_prompt(daemon, loaded, run, stopped, &deadline, prompted_ms, told).await {
            Ok(prompt) => prompt,
            Err(end) => return end,
        };
    let cancel = conversation.cancel();
    let mut accepted = conversation.accepted();
    let mut blocks = conversation.blocks();
    let mut last_head = branch_head(run);
    if run.role == SessionRole::Work
        && matches!(run.begin, Begin::New(_))
        && let Some(head) = last_head
    {
        daemon
            .record_start(run.workforce, run.item, run.session, head)
            .await;
    }
    let mut turns_without_commit = 0;
    // What the agent was asked about and may leave running until the session ends.
    let mut kept: Vec<BackgroundWork> = Vec::new();
    let mut imported = None;
    let mut importing = tokio::time::interval(daemon.launch.intervals.import_commits);
    importing.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if let Err(error) = daemon.records.prompted(run.session, prompt.tells) {
            return not_kept(&daemon.faults, &run.agent_session, &error);
        }
        // What the prompt tells is kept as told once the agent accepted it, not before: a restart
        // in between tells it again rather than never.
        accepted.mark_unchanged();
        // The turn is over once the agent settled: what it left running in the background ended,
        // and so did any turn it took up by itself meanwhile, the last of which counts as the turn.
        let (replied, mut reply_came) = watch::channel(false);
        let turn = async {
            let mut reply = conversation.reply(prompt.text).await?;
            replied.send_replace(true);
            loop {
                let waiting = conversation.background().borrow().besides(&kept).len();
                if waiting > 0 {
                    tracing::info!(
                        "session {}: waiting on {waiting} in the background",
                        run.session.short(),
                    );
                }
                match conversation.settle(&kept, run.background_limit).await? {
                    Settled::Idle => return Ok(reply),
                    Settled::Turn(stop, said) => reply = (stop, said),
                    // The agent is asked about what only runs; what still runs after its answer
                    // no longer holds a turn.
                    Settled::Lingering(work) => {
                        tracing::info!(
                            "session {}: {} ran alone in the background for {}, asking the agent about it",
                            run.session.short(),
                            work.len(),
                            humantime::format_duration(run.background_limit)
                        );
                        let described: Vec<String> = work.iter().map(describe).collect();
                        reply = conversation
                            .reply(wf_core::brief::lingering(&described, run.background_limit))
                            .await?;
                        kept.extend(work);
                    }
                }
            }
        };
        tokio::pin!(turn);
        let result = loop {
            tokio::select! {
                // The turn first, so that it is asked for before its time or a stop cancels it: a
                // cancel before that is not meant for it.
                biased;
                result = &mut turn => break result,
                Ok(()) = accepted.changed() => {
                    if let Err(end) = keep_told(daemon, run) {
                        return end;
                    }
                }
                Ok(()) = blocks.changed() => {
                    snapshot_block(daemon, loaded, run, &mut imported).await;
                }
                // The work so far is copied while the turn goes on, for whoever looks at it.
                _ = importing.tick() => import_progress(daemon, loaded, run, &mut imported).await,
                Some(how) = stopped.recv() => {
                    // Once the agent replied, the turn is over: what it left in the background,
                    // and a turn it took up by itself, end with the conversation.
                    let turn_over = *reply_came.borrow()
                        || (matches!(how, Stop::AfterTurn)
                            && tokio::time::timeout(
                                GRACE,
                                until_replied(turn.as_mut(), &mut reply_came),
                            )
                            .await
                            .is_ok());
                    if turn_over {
                        import_progress(daemon, loaded, run, &mut imported).await;
                    } else {
                        cancel.cancel();
                        let _ = tokio::time::timeout(
                            CANCEL_GRACE,
                            until_replied(turn.as_mut(), &mut reply_came),
                        )
                        .await;
                    }
                    if accepted.has_changed().unwrap_or(false)
                        && let Err(end) = keep_told(daemon, run)
                    {
                        return end;
                    }
                    return End::Over;
                }
                () = sleep_until(deadline) => {
                    tracing::debug!("session {}: ran out of time, cancelling its turn", run.session.short());
                    if !*reply_came.borrow() {
                        cancel.cancel();
                        let _ = tokio::time::timeout(
                            CANCEL_GRACE,
                            until_replied(turn.as_mut(), &mut reply_came),
                        )
                        .await;
                    }
                    return End::Interrupt(Interruption::TimedOut);
                }
            }
        };
        // The turn may end before the loop above saw that it was accepted.
        if accepted.has_changed().unwrap_or(false)
            && let Err(end) = keep_told(daemon, run)
        {
            return end;
        }
        let (_stop_reason, mut last_message) = match result {
            Ok(reply) => reply,
            Err(error) if error.needs_login() => {
                return login_lapsed(daemon, run, &error);
            }
            Err(error) if error.usage_limit(Timestamp::now()).is_some() => {
                return usage_limit(daemon, run, &error);
            }
            Err(wf_harness::Error::Transcript(error)) => {
                return transcript_failed(&daemon.faults, &run.transcript, &error);
            }
            Err(error) if error.misunderstood() && protocol == Protocol::V2 => {
                return misunderstood(run, "stopped answering", &error);
            }
            // A harness that crashes, hangs or refuses a turn it was reached for may do so for
            // the work.
            Err(
                error @ (wf_harness::Error::Protocol(_)
                | wf_harness::Error::Panicked
                | wf_harness::Error::ExitedBeforeOpen
                | wf_harness::Error::Killed
                | wf_harness::Error::Ended
                | wf_harness::Error::Silent(_)
                | wf_harness::Error::CannotResume
                | wf_harness::Error::UnknownModel { .. }),
            ) => {
                return failed(format!(
                    "{} stopped answering: {}",
                    run.agent,
                    wf_core::error_chain(&error)
                ));
            }
        };
        daemon.faults.harness_answered(&run.harness);
        // A block that ended right before the turn is a block of its own.
        if blocks.has_changed().unwrap_or(false) {
            blocks.mark_unchanged();
            snapshot_block(daemon, loaded, run, &mut imported).await;
        }
        import_progress(daemon, loaded, run, &mut imported).await;
        if run.role == SessionRole::Work {
            daemon
                .snapshot_work(
                    run.workforce,
                    loaded,
                    run.item,
                    run.session,
                    SnapshotPoint::TurnEnd,
                )
                .await;
        }

        // The agent submitted and ended its turn while the checks run: nothing to say to it until
        // they are done. The daemon runs them, not the agent, so the wait does not count against
        // the session's time.
        let waiting_since = Instant::now();
        let went_on = loop {
            tokio::select! {
                biased;
                // A halt stops the checks before it stops the session: nothing they came to is
                // told, as the session is resumed by the next daemon.
                () = daemon.until_halted() => return End::Over,
                () = daemon.submissions.until_settled(run.session) => {}
                Some(_) = stopped.recv() => return End::Over,
            }
            let Some(finish) = daemon.submissions.passed_finish(run.session) else {
                break None;
            };
            match end_submitted(daemon, loaded, run, finish).await {
                Submitted::Ended => return End::Over,
                Submitted::WentOn(prompt) => break Some(prompt),
                Submitted::Checking => {}
            }
        };
        let waited = waiting_since.elapsed();
        deadline = deadline.map(|deadline| deadline + waited);
        if let Some(went_on) = went_on {
            last_head = branch_head(run);
            turns_without_commit = 0;
            prompt = went_on;
            continue;
        }
        if let Some(failed) = daemon.submissions.take_failure(run.session) {
            last_head = branch_head(run);
            turns_without_commit = 0;
            // The prompt tells the change request that says which checks failed.
            let mut told = daemon.records.told(run.session).unwrap_or_default();
            told.comments.extend(failed.comment);
            prompt = after_turn(loaded, run, &told, failed.prompt).await;
            prompt.tells.comments.extend(failed.comment);
            continue;
        }

        let head = branch_head(run);
        if head != last_head {
            turns_without_commit = 0;
            last_head = head;
        } else {
            turns_without_commit += 1;
        }
        let machine_fault = daemon.faults.blocking_all();
        let (session, nudges) = (run.session, run.nudges);
        let Ok((outcome, live)) = daemon
            .read(loaded, move |state| {
                (
                    state.turn_outcome(session, turns_without_commit, nudges, machine_fault),
                    session_is_live(state, session),
                )
            })
            .await
        else {
            return failed("the workforce could not be read".to_string());
        };
        match outcome {
            TurnOutcome::Close => return closed(live),
            TurnOutcome::Continue => {
                prompt = after_turn(loaded, run, &told_now(daemon, run), nudge(run).await).await
            }
            TurnOutcome::MachineFault(fault) => {
                return End::Interrupt(Interruption::MachineFault(fault));
            }
            TurnOutcome::GiveUp => {
                // Before it is cut to the length of a comment, which could cut a key too.
                scrubber.scrub(&mut last_message);
                return End::Interrupt(Interruption::GaveUp {
                    turns: turns_without_commit,
                    last_message,
                });
            }
            TurnOutcome::Park => match park(daemon, loaded, run, stopped, &deadline).await {
                None => {
                    prompt = resumed(loaded, run, &told_now(daemon, run)).await;
                    turns_without_commit = 0;
                }
                Some(end) => return end,
            },
        }
    }
}

/// Drives `turn` until the agent replied to its prompt, or the turn failed before.
async fn until_replied<T>(
    turn: std::pin::Pin<&mut impl Future<Output = T>>,
    reply_came: &mut watch::Receiver<bool>,
) {
    tokio::select! {
        _ = turn => {}
        _ = reply_came.wait_for(|came| *came) => {}
    }
}

/// What came of ending a session whose checks passed.
enum Submitted {
    Ended,
    /// Something was written for the session meanwhile: it goes on with this prompt, which tells
    /// it, and submits again or changes the work.
    WentOn(Prompt),
    /// Its checks run again.
    Checking,
}

/// Ends the session as `finish` says, now that the checks of its submission passed, unless
/// something was written for it that it was not told: it would have submitted not knowing it.
async fn end_submitted(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    run: &Run,
    finish: Finish,
) -> Submitted {
    if let Some(untold) = untold_at_submission(loaded, run.session, told_now(daemon, run)).await {
        daemon.submissions.went_on(run.session);
        return Submitted::WentOn(untold);
    }
    let ended = daemon
        .finish_session(
            run.workforce,
            loaded,
            run.session,
            SessionEnd::Finish(finish),
        )
        .await;
    match ended {
        Ok(EndAnswer::Ended) => Submitted::Ended,
        // Written right before the end, which told it as it would have told the agent's own
        // submission.
        Ok(EndAnswer::Untold { told }) => Submitted::WentOn(Prompt::plain(told)),
        Ok(EndAnswer::Checking { .. }) => Submitted::Checking,
        Err(error) => {
            daemon.submissions.went_on(run.session);
            Submitted::WentOn(Prompt::plain(format!(
                "Your submission passed its checks, but was not sent to review: {}\nSubmit \
                 again to try again; the checks do not run again on the same work.",
                wf_core::error_chain(&error)
            )))
        }
    }
}

/// Keeps what the session was told in its record, once the agent accepted the prompt that told the
/// last of it.
fn keep_told(daemon: &Daemon, run: &Run) -> Result<(), End> {
    daemon
        .records
        .keep_told(run.session)
        .map_err(|error| not_kept(&daemon.faults, &run.agent_session, &error))
}

/// What the session was told so far, with what a refused submission told it during its turn.
fn told_now(daemon: &Daemon, run: &Run) -> Told {
    daemon.records.told(run.session).unwrap_or_default()
}

/// What the session was told, as its record keeps it. A record older than that knows only when
/// the session was last prompted, and counts what was written for it until then.
async fn told_so_far(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    session: SessionId,
    record: &AgentSessionRecord,
) -> Told {
    let Some(prompted_ms) = record.prompted_ms else {
        return Told::default();
    };
    let before = || async move {
        daemon
            .read(loaded, move |state| state.told_before(session, prompted_ms))
            .await
            .unwrap_or_default()
    };
    match (&record.told, record.told_body) {
        (Some(comments), Some(body)) => Told {
            comments: comments.clone(),
            body: Some(body),
        },
        (Some(comments), None) => Told {
            comments: comments.clone(),
            body: before().await.body,
        },
        (None, _) => before().await,
    }
}

/// What the session is told first: its brief, or after a restart that it was resumed, with what
/// was written for it and not `told` yet. A session that was parked when the daemon stopped waits
/// until its item is ready again.
async fn first_prompt(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    run: &Run,
    stopped: &mut mpsc::UnboundedReceiver<Stop>,
    deadline: &Option<Instant>,
    prompted_ms: Option<u64>,
    told: &Told,
) -> Result<Prompt, End> {
    let Some(prompted_ms) = prompted_ms else {
        return brief(loaded, run).await.map_err(failed);
    };
    let (session, nudges) = (run.session, run.nudges);
    let machine_fault = daemon.faults.blocking_all();
    let Ok((outcome, resume, live)) = daemon
        .read(loaded, move |state| {
            let resume = state.resume_after_restart(session, prompted_ms);
            // One that waited when the daemon stopped waits on while a hold stands.
            let outcome = match resume {
                Resume::AfterWait => state.parked_outcome(session, nudges, machine_fault),
                Resume::AfterRestart => state.turn_outcome(session, 0, nudges, machine_fault),
            };
            (outcome, resume, session_is_live(state, session))
        })
        .await
    else {
        return Err(failed("the workforce could not be read".to_string()));
    };
    match outcome {
        TurnOutcome::MachineFault(fault) => Err(End::Interrupt(Interruption::MachineFault(fault))),
        TurnOutcome::Continue | TurnOutcome::GiveUp => match resume {
            Resume::AfterWait => Ok(resumed(loaded, run, told).await),
            Resume::AfterRestart => Ok(restarted(loaded, run, told).await),
        },
        TurnOutcome::Close => Err(closed(live)),
        TurnOutcome::Park => match park(daemon, loaded, run, stopped, deadline).await {
            None => Ok(resumed(loaded, run, told).await),
            Some(end) => Err(end),
        },
    }
}

fn failed(because: String) -> End {
    End::Interrupt(Interruption::Failed { because })
}

/// The agent of the session and wf did not understand each other in ACP v2, as `error` says,
/// which may be a draft of v2 on one side that the other does not speak: the session fails, and
/// the item and the daemon log say how its harness goes back to v1.
fn misunderstood(run: &Run, what: &str, error: &wf_harness::Error) -> End {
    let because = format!(
        "{} {what}: {}; {} was spoken to in ACP v2, which is unstable upstream, and a draft of it \
         may differ between the harness and wf: `[acp.harness.{}] protocol = \"v1\"` in the \
         machine config goes back to v1 for it",
        run.agent,
        wf_core::error_chain(error),
        run.harness,
        run.harness,
    );
    tracing::warn!("session {}: {because}", run.session.short());
    failed(because)
}

/// The session's record at `path` cannot be written, so a restart would not resume it as it is.
fn not_kept(faults: &Faults, path: &Path, error: &std::io::Error) -> End {
    if faults.note_space("the record of a session", error) {
        return End::Interrupt(Interruption::MachineFault(MachineFault::NoSpace));
    }
    failed(format!(
        "the record of the session {} cannot be written: {error}",
        path.display()
    ))
}

/// The session's transcript at `path` cannot be written, so nobody could follow it.
fn transcript_failed(faults: &Faults, path: &Path, error: &std::io::Error) -> End {
    if faults.note_space("a transcript", error) {
        return End::Interrupt(Interruption::MachineFault(MachineFault::NoSpace));
    }
    failed(format!(
        "the transcript {} cannot be written: {error}",
        path.display()
    ))
}

/// The harness of the session cannot carry it, as `what` says: the session ends for `fault`, and
/// the agents of the harness wait until it is tried again.
fn harness_fault(daemon: &Daemon, run: &Run, fault: HarnessFault, what: String) -> End {
    daemon.faults.note_harness(&run.harness, fault, what, None);
    End::Interrupt(Interruption::MachineFault(fault.into()))
}

/// The harness of the session says it needs a login, as `error` tells. In Fence, where a harness
/// keeps its state in a directory of wf's unless the machine config moves it, the principal is
/// told how to give it one.
fn login_lapsed(daemon: &Daemon, run: &Run, error: &wf_harness::Error) -> End {
    let mut what = wf_core::error_chain(error);
    let harness = wf_harness::KnownHarness::from_name(run.harness.as_str());
    match (&run.sandbox, harness) {
        (SandboxConfig::Fence(_), Some(harness)) => {
            let home = daemon.launch.data_dir.harness_home(harness);
            if let Some(help) = crate::sandbox::login_help(harness, &home, &run.environment) {
                what = format!("{what}; {help}");
            }
        }
        (SandboxConfig::Fence(_) | SandboxConfig::Off {} | SandboxConfig::External {}, _) => {}
    }
    harness_fault(daemon, run, HarnessFault::LoginLapsed, what)
}

/// The harness of the session says its usage limit is reached, as `error` tells: the session
/// ends for it, and the agents of the harness wait until the reset, or until they are tried
/// again when `error` gives none.
fn usage_limit(daemon: &Daemon, run: &Run, error: &wf_harness::Error) -> End {
    let resets_at_ms = error
        .usage_limit(Timestamp::now())
        .and_then(|limit| limit.resets_at)
        .and_then(|at| u64::try_from(at.as_millisecond()).ok());
    daemon.faults.note_harness(
        &run.harness,
        HarnessFault::UsageLimit,
        wf_core::error_chain(error),
        resets_at_ms,
    );
    End::Interrupt(Interruption::MachineFault(MachineFault::UsageLimit))
}

/// One line about `work`, as the agent is told it runs.
fn describe(work: &BackgroundWork) -> String {
    let kind = match work.kind {
        BackgroundKind::Terminal => "terminal",
        BackgroundKind::ToolCall => "tool call",
        BackgroundKind::Subagent => "subagent",
        BackgroundKind::Other => "other work",
    };
    match &work.title {
        Some(title) => format!("{kind}: `{title}`"),
        None => format!("{kind}, untitled"),
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// What a session that goes on is told after a turn: how to end it, and for work whose
/// submission left a rebase stopped at a conflict, which files to resolve.
async fn nudge(run: &Run) -> String {
    let stopped = match run.role {
        SessionRole::Work => {
            let (git, directory) = (run.git.clone(), run.directory.clone());
            blocking(move || git.stopped_rebase(&directory))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(StoppedRebase::NotStopped)
        }
        SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose => {
            StoppedRebase::NotStopped
        }
    };
    match stopped {
        StoppedRebase::Conflict { paths } => {
            wf_core::brief::rebase_nudge(run.item, &run.target, &paths)
        }
        StoppedRebase::Stopped | StoppedRebase::NotStopped => {
            wf_core::brief::nudge(run.item, run.role.clone())
        }
    }
}

/// Copies the commits of a work session so far into the principal's repository, so that its
/// branch there, and what shows the work of the item, is where the agent has got to. A session
/// that has ended is left alone: what it submitted is under review.
async fn import_progress(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    run: &Run,
    imported: &mut Option<CommitId>,
) {
    if run.role != SessionRole::Work {
        return;
    }
    // Nothing new since the last copy.
    let head = branch_head(run);
    if head.is_none() || head == *imported {
        return;
    }
    let session = run.session;
    // Whether it is live is read while this holds the refs: an end written after it is read by
    // the refs pass that follows the copy, which removes a branch the item no longer needs.
    let _writing = loaded.item_refs.lock().await;
    let live = daemon
        .read(loaded, move |state| session_is_live(state, session))
        .await
        .unwrap_or(false);
    if !live {
        return;
    }
    let (git, directory, item, target) = (
        run.git.clone(),
        run.directory.clone(),
        run.item,
        run.target.clone(),
    );
    let copied =
        blocking(move || git.import_commits(&directory, item, &target, ImportMode::InProgress))
            .await;
    match copied {
        Ok(Ok(_)) => {
            *imported = head;
            loaded.commits.copied_here();
        }
        Ok(Err(error)) => tracing::warn!(
            "session {}: could not copy its commits: {}",
            run.session,
            wf_core::error_chain(&error)
        ),
        Err(error) => tracing::warn!("session {}: {error}", run.session),
    }
}

/// Takes the snapshot of a work session at the end of a block of tool calls, after copying its
/// commits, as at the end of a turn.
async fn snapshot_block(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    run: &Run,
    imported: &mut Option<CommitId>,
) {
    if run.role != SessionRole::Work {
        return;
    }
    import_progress(daemon, loaded, run, imported).await;
    daemon
        .snapshot_work(
            run.workforce,
            loaded,
            run.item,
            run.session,
            SnapshotPoint::Block,
        )
        .await;
}

/// The head of the branch of the item in the agent's own repository.
fn branch_head(run: &Run) -> Option<CommitId> {
    wf_vcs::agent_branch_head(&run.directory, &run.branch)
}

/// How the task ends when a turn outcome says to close: the session ended already, or its item
/// moved on under it.
fn closed(live: bool) -> End {
    if live {
        End::Interrupt(Interruption::MovedOn)
    } else {
        End::Over
    }
}

fn session_is_live(state: &State, session: SessionId) -> bool {
    state
        .session(session)
        .is_some_and(|session| session.is_live())
}

/// Waits until the item is ready again, keeping the harness and its conversation. `None` when it
/// is; otherwise how the task ends instead.
async fn park(
    daemon: &Arc<Daemon>,
    loaded: &Arc<Loaded>,
    run: &Run,
    stopped: &mut mpsc::UnboundedReceiver<Stop>,
    deadline: &Option<Instant>,
) -> Option<End> {
    let mut heads = loaded.storage.watch_heads();
    let wake = Instant::now() + run.park_timeout;
    loop {
        let (session, nudges) = (run.session, run.nudges);
        let Ok((outcome, live)) = daemon
            .read(loaded, move |state| {
                (
                    state.parked_outcome(session, nudges, None),
                    session_is_live(state, session),
                )
            })
            .await
        else {
            return Some(End::Over);
        };
        // A parked session needs nothing of the machine: it waits, whatever is wrong with it.
        match outcome {
            TurnOutcome::Park | TurnOutcome::MachineFault(_) => {}
            TurnOutcome::Close => return Some(closed(live)),
            TurnOutcome::Continue | TurnOutcome::GiveUp => return None,
        }
        tokio::select! {
            changed = heads.changed() => {
                if changed.is_err() {
                    return Some(End::Over);
                }
            }
            Some(_) = stopped.recv() => return Some(End::Over),
            () = tokio::time::sleep_until(wake) => return Some(End::Interrupt(Interruption::TimedOut)),
            () = sleep_until(*deadline) => return Some(End::Interrupt(Interruption::TimedOut)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_that_fails_for_lack_of_space_ends_the_session_for_the_machine() {
        let path = Path::new("session.json");
        for end in [not_kept, transcript_failed] {
            let faults = Faults::default();
            let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
            assert!(matches!(
                end(&faults, path, &full),
                End::Interrupt(Interruption::MachineFault(MachineFault::NoSpace))
            ));
            assert_eq!(faults.blocking_all(), Some(MachineFault::NoSpace));

            let faults = Faults::default();
            let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
            assert!(matches!(
                end(&faults, path, &denied),
                End::Interrupt(Interruption::Failed { because }) if because.contains("session.json")
            ));
            assert!(faults.current().is_empty(), "other failures are the work's");
        }
    }
}
