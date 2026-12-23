use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::AcpAgentConfig;
use wf_harness::{
    Background, BackgroundKind, BackgroundWork, Conversation, Direction, Error, FurtherPrompts,
    Launch, Model, NotInserted, Opening, Permission, PermissionRequest, Protocol, Settled,
    StopReason, TranscriptEntry,
};

/// Long enough that the fake agent, which answers at once, is never silent for it.
const SILENCE_LIMIT: Duration = Duration::from_secs(60);
/// A silence limit the tests of silence wait out.
const SHORT_SILENCE: Duration = Duration::from_millis(200);
/// Bounds a wait for the end of a turn, so that a hang fails.
const DEADLINE: Duration = Duration::from_secs(10);

const BOTH: [Protocol; 2] = [Protocol::V1, Protocol::V2];

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn entries(&self) -> Vec<TranscriptEntry> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl io::Write for SharedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn fake_agent() -> AcpAgentConfig {
    AcpAgentConfig::new(env!("CARGO_BIN_EXE_fake-acp-agent"))
}

/// The fake agent, following `script` instead of its default, which is kept in `directory`.
fn scripted_agent(directory: &tempfile::TempDir, script: &str) -> AcpAgentConfig {
    let path = directory.path().join("script.txt");
    std::fs::write(&path, script).unwrap();
    fake_agent().env("FAKE_AGENT_SCRIPT", path.to_string_lossy())
}

/// A new session of `agent` in `directory` in `protocol`, whose permissions are all allowed.
fn launch<W>(
    protocol: Protocol,
    agent: AcpAgentConfig,
    directory: &tempfile::TempDir,
    transcript: W,
) -> Launch<W> {
    Launch {
        agent,
        protocol,
        opening: Opening::New,
        model: None,
        directory: directory.path().to_path_buf(),
        permissions: Arc::new(Permission::Allow),
        transcript,
        scrubber: Default::default(),
        silence_limit: SILENCE_LIMIT,
    }
}

fn sent_methods(entries: &[TranscriptEntry]) -> Vec<&str> {
    entries
        .iter()
        .filter(|entry| entry.direction == Direction::ToAgent)
        .filter_map(|entry| entry.message["method"].as_str())
        .collect()
}

async fn run_fake_agent(protocol: Protocol, permissions: Permission) -> Vec<TranscriptEntry> {
    let directory = tempfile::tempdir().unwrap();
    let buffer = SharedBuffer::default();
    let mut conversation = Conversation::start(Launch {
        permissions: Arc::new(permissions),
        ..launch(protocol, fake_agent(), &directory, buffer.clone())
    })
    .await
    .unwrap();
    assert_eq!(conversation.protocol(), protocol);
    let stop_reason = conversation.prompt("do the thing").await.unwrap();
    assert!(matches!(stop_reason, StopReason::EndTurn));
    conversation.close().await.unwrap();
    buffer.entries()
}

#[tokio::test]
async fn records_both_directions_and_the_agent_log() {
    for protocol in BOTH {
        let entries = run_fake_agent(protocol, Permission::Allow).await;
        assert_eq!(
            sent_methods(&entries),
            ["initialize", "session/new", "session/prompt"],
            "{protocol}"
        );
        assert!(entries.iter().any(|entry| {
            entry.direction == Direction::AgentLog
                && entry.message.as_str() == Some("fake agent got a prompt")
        }));
    }
}

/// Whether the agent told in `entries` that its permission request was answered `chosen`.
fn told_permission(entries: &[TranscriptEntry], chosen: &str) -> bool {
    entries.iter().any(|entry| {
        entry.direction == Direction::FromAgent
            && entry.message["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains(&format!("permission: {chosen}")))
    })
}

#[tokio::test]
async fn allowed_permissions_are_granted() {
    for protocol in BOTH {
        let entries = run_fake_agent(protocol, Permission::Allow).await;
        assert!(told_permission(&entries, "yes"), "{protocol}");
    }
}

#[tokio::test]
async fn denied_permissions_are_rejected() {
    for protocol in BOTH {
        let entries = run_fake_agent(protocol, Permission::Deny).await;
        assert!(told_permission(&entries, "no"), "{protocol}");
    }
}

/// Allows each permission request and keeps it.
#[derive(Clone, Default)]
struct Recording(Arc<Mutex<Vec<PermissionRequest>>>);

impl wf_harness::Permissions for Recording {
    fn decide(
        &self,
        request: PermissionRequest,
    ) -> agent_client_protocol::BoxFuture<'_, wf_harness::Decision> {
        self.0.lock().unwrap().push(request.clone());
        Permission::Allow.decide(request)
    }
}

#[tokio::test]
async fn a_permission_request_says_what_it_is_for() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let recording = Recording::default();
        let mut conversation = Conversation::start(Launch {
            permissions: Arc::new(recording.clone()),
            ..launch(
                protocol,
                scripted_agent(&directory, "permission\npermission ls -la"),
                &directory,
                SharedBuffer::default(),
            )
        })
        .await
        .unwrap();
        conversation.reply("go").await.unwrap();
        conversation.close().await.unwrap();
        let requests = recording.0.lock().unwrap().clone();
        let [edit, command] = &requests[..] else {
            panic!("{protocol}: two requests, not {requests:?}");
        };
        assert_eq!(edit.title, "Edit file", "{protocol}");
        assert_eq!(edit.command(), None, "{protocol}");
        assert_eq!(command.command(), Some("ls -la"), "{protocol}");
    }
}

#[tokio::test]
async fn one_session_takes_several_prompts() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let buffer = SharedBuffer::default();
        let mut conversation =
            Conversation::start(launch(protocol, fake_agent(), &directory, buffer.clone()))
                .await
                .unwrap();
        for prompt in ["first", "second"] {
            let stop_reason = conversation.prompt(prompt).await.unwrap();
            assert!(matches!(stop_reason, StopReason::EndTurn), "{protocol}");
        }
        conversation.close().await.unwrap();
        assert_eq!(
            sent_methods(&buffer.entries()),
            [
                "initialize",
                "session/new",
                "session/prompt",
                "session/prompt"
            ],
            "{protocol}"
        );
    }
}

#[tokio::test]
async fn a_reply_holds_what_the_agent_said_in_its_turn() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(Launch {
            permissions: Arc::new(Permission::Deny),
            ..launch(protocol, fake_agent(), &directory, SharedBuffer::default())
        })
        .await
        .unwrap();
        let (stop_reason, said) = conversation.reply("do the thing").await.unwrap();
        assert!(matches!(stop_reason, StopReason::EndTurn), "{protocol}");
        assert!(said.contains("permission: no"), "{protocol}: {said}");
        conversation.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_subagent_going_idle_does_not_end_the_turn() {
    let directory = tempfile::tempdir().unwrap();
    let buffer = SharedBuffer::default();
    let mut conversation = Conversation::start(launch(
        Protocol::V2,
        scripted_agent(&directory, "subagent helping out\nsay all done"),
        &directory,
        buffer.clone(),
    ))
    .await
    .unwrap();
    let (stop_reason, said) = conversation.reply("go").await.unwrap();
    assert!(matches!(stop_reason, StopReason::EndTurn));
    assert_eq!(said, "all done");
    conversation.close().await.unwrap();
    assert!(
        buffer
            .entries()
            .iter()
            .any(|entry| entry.message.to_string().contains("helping out")),
        "the subagent's updates are recorded"
    );
}

#[tokio::test]
async fn a_turn_the_agent_fails_tells_why() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(launch(
            protocol,
            scripted_agent(&directory, "login\nturn\nlimit"),
            &directory,
            SharedBuffer::default(),
        ))
        .await
        .unwrap();
        let error = conversation.reply("go").await.unwrap_err();
        assert!(error.needs_login(), "{protocol}: {error:?}");
        let _ = conversation.close().await;

        let mut conversation = Conversation::start(launch(
            protocol,
            scripted_agent(&directory, "limit"),
            &directory,
            SharedBuffer::default(),
        ))
        .await
        .unwrap();
        let error = conversation.reply("go").await.unwrap_err();
        assert!(
            error.usage_limit(jiff::Timestamp::now()).is_some(),
            "{protocol}: {error:?}"
        );
        let _ = conversation.close().await;
    }
}

#[tokio::test]
async fn an_agent_that_cannot_start_is_an_error() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let result = Conversation::start(launch(
            protocol,
            AcpAgentConfig::new("/nonexistent/agent"),
            &directory,
            SharedBuffer::default(),
        ))
        .await;
        assert!(result.is_err(), "{protocol}");
    }
}

#[tokio::test]
async fn an_agent_that_offers_only_v1_is_spoken_to_in_v1() {
    let directory = tempfile::tempdir().unwrap();
    let buffer = SharedBuffer::default();
    let mut conversation = Conversation::start(launch(
        Protocol::V2,
        fake_agent().env("FAKE_AGENT_PROTOCOL", "v1"),
        &directory,
        buffer.clone(),
    ))
    .await
    .unwrap();
    assert_eq!(conversation.protocol(), Protocol::V1);
    let (stop_reason, said) = conversation.reply("do the thing").await.unwrap();
    assert!(matches!(stop_reason, StopReason::EndTurn));
    assert!(said.contains("permission: yes"), "{said}");
    conversation.close().await.unwrap();
    let versions: Vec<_> = buffer
        .entries()
        .into_iter()
        .filter_map(|entry| entry.message["result"]["protocolVersion"].as_u64())
        .collect();
    assert_eq!(versions, [1], "the agent answers initialize in v1");
    assert_eq!(
        sent_methods(&buffer.entries()),
        ["initialize", "session/new", "session/prompt"],
        "the agent goes on in v1 on the same connection"
    );
}

#[tokio::test]
async fn the_models_an_agent_offers_are_read_from_a_new_session() {
    let directory = tempfile::tempdir().unwrap();
    let models = wf_harness::models(fake_agent(), directory.path().to_path_buf())
        .await
        .unwrap();
    let model = |value: &str, name: &str, is_default| Model {
        value: value.into(),
        name: name.into(),
        is_default,
    };
    assert_eq!(
        models,
        [model("fast", "Fast", true), model("deep", "Deep", false)]
    );
}

#[tokio::test]
async fn the_models_are_read_from_an_agent_that_exits_with_an_error_when_it_is_stopped() {
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("script");
    std::fs::write(&script, "unclean").unwrap();
    let models = wf_harness::models(
        fake_agent().env("FAKE_AGENT_SCRIPT", script.to_str().unwrap()),
        directory.path().to_path_buf(),
    )
    .await
    .unwrap();
    let values: Vec<&str> = models.iter().map(|model| model.value.as_str()).collect();
    assert_eq!(values, ["fast", "deep"]);
}

async fn model_of_a_new_session(protocol: Protocol, model: Option<&str>) -> Option<String> {
    let directory = tempfile::tempdir().unwrap();
    let conversation = Conversation::start(Launch {
        model: model.map(str::to_string),
        ..launch(protocol, fake_agent(), &directory, SharedBuffer::default())
    })
    .await
    .unwrap();
    let current = conversation.model().map(str::to_string);
    conversation.close().await.unwrap();
    current
}

#[tokio::test]
async fn a_conversation_knows_the_model_its_session_runs_with() {
    for protocol in BOTH {
        assert_eq!(
            model_of_a_new_session(protocol, None).await.as_deref(),
            Some("fast"),
            "{protocol}"
        );
        assert_eq!(
            model_of_a_new_session(protocol, Some("Deep"))
                .await
                .as_deref(),
            Some("deep"),
            "{protocol}"
        );
    }
}

/// Opens a session of an agent that offers `reopens` in v1, runs its first turn, then reopens
/// the session in a second conversation and runs the next turn: what the agent said in it, and
/// the transcript of the second conversation; or why it could not be reopened.
async fn reopen(
    protocol: Protocol,
    reopens: &str,
) -> Result<(String, Vec<TranscriptEntry>), Error> {
    let directory = tempfile::tempdir().unwrap();
    let agent = scripted_agent(&directory, "say said before\nturn\nsay said after")
        .env("FAKE_AGENT_REOPENS", reopens);
    let mut first = Conversation::start(launch(
        protocol,
        agent.clone(),
        &directory,
        SharedBuffer::default(),
    ))
    .await
    .unwrap();
    first.reply("start").await.unwrap();
    let session = first.session().clone();
    first.close().await.unwrap();

    let buffer = SharedBuffer::default();
    let mut conversation = Conversation::start(Launch {
        opening: Opening::Resume(session.clone()),
        ..launch(protocol, agent, &directory, buffer.clone())
    })
    .await?;
    assert_eq!(conversation.session(), &session);
    let (_, said) = conversation.reply("go on").await.unwrap();
    conversation.close().await.unwrap();
    Ok((said, buffer.entries()))
}

#[tokio::test]
async fn a_session_is_resumed_when_the_agent_can() {
    for protocol in BOTH {
        let (said, entries) = reopen(protocol, "resume").await.unwrap();
        assert_eq!(
            sent_methods(&entries),
            ["initialize", "session/resume", "session/prompt"],
            "{protocol}"
        );
        assert_eq!(said, "said after", "{protocol}");
    }
}

#[tokio::test]
async fn a_loaded_session_does_not_record_or_hear_its_history_again() {
    let (said, entries) = reopen(Protocol::V1, "load").await.unwrap();
    assert_eq!(
        sent_methods(&entries),
        ["initialize", "session/load", "session/prompt"]
    );
    assert_eq!(said, "said after");
    assert!(
        !entries
            .iter()
            .any(|entry| entry.message.to_string().contains("said before")),
        "the replay is not recorded"
    );
}

#[tokio::test]
async fn an_agent_that_cannot_reopen_sessions_says_so() {
    assert!(matches!(
        reopen(Protocol::V1, "").await,
        Err(Error::CannotResume)
    ));
}

/// On macOS std creates pipes and sockets close-on-exec in two steps, so another thread can spawn
/// a process in between that inherits one: an agent holds only stdin, stdout and stderr, whatever
/// wf has open without close-on-exec when it starts.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn an_agent_inherits_no_descriptor_of_wf() {
    use std::os::fd::FromRawFd;

    let mut ends = [0; 2];
    // SAFETY: `pipe` writes two descriptors into the array it is given.
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
    // SAFETY: the descriptors were just opened and are owned here alone.
    let _ends = ends.map(|end| unsafe { std::os::fd::OwnedFd::from_raw_fd(end) });
    let directory = tempfile::tempdir().unwrap();
    let held = directory.path().join("descriptors");
    let agent = fake_agent().env("FAKE_AGENT_DESCRIPTORS", held.to_string_lossy());
    wf_harness::models(agent, directory.path().to_path_buf())
        .await
        .unwrap();
    let descriptors = std::fs::read_to_string(held).unwrap();
    assert_eq!(descriptors.lines().collect::<Vec<_>>(), ["0", "1", "2"]);
}

/// A transcript on a full disk.
struct FullDisk;

impl io::Write for FullDisk {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::StorageFull))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_turn_whose_transcript_cannot_be_written_fails() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation =
            Conversation::start(launch(protocol, fake_agent(), &directory, FullDisk))
                .await
                .unwrap();
        let Err(Error::Transcript(error)) = conversation.reply("do the thing").await else {
            panic!("{protocol}: the turn fails");
        };
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        let _ = conversation.close().await;
    }
}

#[tokio::test]
async fn a_prompt_is_accepted_once_the_agent_takes_it_up() {
    // How many prompts an agent that follows `script` accepted in a turn it never ends.
    async fn accepted(protocol: Protocol, script: &str) -> u64 {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(Launch {
            silence_limit: SHORT_SILENCE,
            ..launch(
                protocol,
                scripted_agent(&directory, script),
                &directory,
                SharedBuffer::default(),
            )
        })
        .await
        .unwrap();
        let accepted = conversation.accepted();
        let reply = tokio::time::timeout(DEADLINE, conversation.reply("hello"))
            .await
            .expect("the turn ends");
        assert!(matches!(reply, Err(Error::Silent(_))), "{reply:?}");
        let _ = conversation.close().await;
        *accepted.borrow()
    }
    for protocol in BOTH {
        assert_eq!(
            accepted(protocol, "silent").await,
            0,
            "{protocol}: sent, but never taken up"
        );
        assert_eq!(
            accepted(protocol, "say on it\nsilent").await,
            1,
            "{protocol}"
        );
    }
    assert_eq!(
        accepted(Protocol::V1, "commands\nsilent").await,
        0,
        "an update about the session is not about the prompt"
    );
    assert_eq!(
        accepted(Protocol::V2, "commands\nsilent").await,
        1,
        "a v2 agent says so when it takes the prompt"
    );
}

#[tokio::test]
async fn a_block_of_tool_calls_ends_with_the_text_after_it_or_after_fifty_calls() {
    // How many blocks of tool calls ended in a turn of an agent that follows `script`.
    async fn blocks(protocol: Protocol, script: &str) -> u64 {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(launch(
            protocol,
            scripted_agent(&directory, script),
            &directory,
            SharedBuffer::default(),
        ))
        .await
        .unwrap();
        let blocks = conversation.blocks();
        conversation.reply("hello").await.unwrap();
        conversation.close().await.unwrap();
        *blocks.borrow()
    }
    for protocol in BOTH {
        assert_eq!(
            blocks(protocol, "say thinking\nsay still thinking").await,
            0
        );
        assert_eq!(
            blocks(
                protocol,
                "tool Read\nsay read it\nsay more\ntool Edit\ntool Run\nsay done"
            )
            .await,
            2,
            "{protocol}: text ends a block once, however many chunks follow"
        );
        assert_eq!(
            blocks(protocol, "say start\ntool Run").await,
            0,
            "{protocol}: the end of the turn is no block"
        );
        let calls = |count| "tool Run\n".repeat(count);
        let fifty = usize::try_from(wf_harness::BLOCK_CALLS).unwrap();
        assert_eq!(blocks(protocol, &calls(fifty - 1)).await, 0, "{protocol}");
        assert_eq!(blocks(protocol, &calls(fifty)).await, 1, "{protocol}");
        assert_eq!(
            blocks(protocol, &format!("{}say done", calls(fifty + 1))).await,
            2,
            "{protocol}: the call after the fiftieth starts a block of its own"
        );
    }
}

/// Answers each permission request after a while, as a principal does.
struct Slowly(Duration);

impl wf_harness::Permissions for Slowly {
    fn decide(
        &self,
        request: PermissionRequest,
    ) -> agent_client_protocol::BoxFuture<'_, wf_harness::Decision> {
        Box::pin(async move {
            tokio::time::sleep(self.0).await;
            Permission::Allow.decide(request).await
        })
    }
}

#[tokio::test]
async fn waiting_on_a_permission_is_not_silence() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(Launch {
            permissions: Arc::new(Slowly(3 * SHORT_SILENCE)),
            silence_limit: SHORT_SILENCE,
            ..launch(protocol, fake_agent(), &directory, SharedBuffer::default())
        })
        .await
        .unwrap();
        let (_, said) = conversation.reply("do the thing").await.unwrap();
        assert!(said.contains("permission: yes"), "{protocol}: {said}");
        conversation.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_cancel_during_a_turn_ends_it() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(launch(
            protocol,
            scripted_agent(&directory, "say waiting\nhang"),
            &directory,
            SharedBuffer::default(),
        ))
        .await
        .unwrap();
        let cancel = conversation.cancel();
        // The prompt is accepted before the turn ends: once it is, the turn runs.
        let mut accepted = conversation.accepted();
        let canceller = tokio::spawn(async move {
            accepted.wait_for(|turns| *turns == 1).await.unwrap();
            cancel.cancel();
        });
        let stop_reason = tokio::time::timeout(DEADLINE, conversation.prompt("hang"))
            .await
            .expect("the turn ends")
            .unwrap();
        assert!(matches!(stop_reason, StopReason::Cancelled), "{protocol}");
        canceller.await.unwrap();
        let _ = conversation.close().await;
    }
}

/// Tells when a permission request comes, and never answers it.
struct Undecided(Arc<tokio::sync::Notify>);

impl wf_harness::Permissions for Undecided {
    fn decide(
        &self,
        _request: PermissionRequest,
    ) -> agent_client_protocol::BoxFuture<'_, wf_harness::Decision> {
        self.0.notify_one();
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn a_cancel_while_a_permission_is_asked_for_answers_it_cancelled() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let asked = Arc::new(tokio::sync::Notify::new());
        let mut conversation = Conversation::start(Launch {
            permissions: Arc::new(Undecided(Arc::clone(&asked))),
            ..launch(protocol, fake_agent(), &directory, SharedBuffer::default())
        })
        .await
        .unwrap();
        let cancel = conversation.cancel();
        let canceller = tokio::spawn(async move {
            asked.notified().await;
            cancel.cancel();
        });
        let (stop_reason, said) = tokio::time::timeout(DEADLINE, conversation.reply("go"))
            .await
            .expect("the turn ends")
            .unwrap();
        assert!(matches!(stop_reason, StopReason::Cancelled), "{protocol}");
        assert!(said.contains("permission: cancelled"), "{protocol}: {said}");
        canceller.await.unwrap();
        conversation.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_cancel_right_after_a_turn_is_asked_for_ends_it() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(launch(
            protocol,
            scripted_agent(&directory, "hang"),
            &directory,
            SharedBuffer::default(),
        ))
        .await
        .unwrap();
        let cancel = conversation.cancel();
        let ended = {
            let turn = conversation.reply("hang");
            tokio::pin!(turn);
            // Polled once, the turn is asked for, and the conversation may not have picked it up
            // yet.
            assert!(
                tokio::time::timeout(Duration::ZERO, &mut turn)
                    .await
                    .is_err()
            );
            cancel.cancel();
            tokio::time::timeout(DEADLINE, turn).await
        };
        let (stop_reason, _) = ended.expect("the turn ends").unwrap();
        assert!(matches!(stop_reason, StopReason::Cancelled), "{protocol}");
        let _ = conversation.close().await;
    }
}

#[tokio::test]
async fn a_cancel_between_turns_does_not_cancel_the_next_turn() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(launch(
            protocol,
            fake_agent(),
            &directory,
            SharedBuffer::default(),
        ))
        .await
        .unwrap();
        conversation.cancel().cancel();
        let (stop_reason, said) = conversation.reply("do the thing").await.unwrap();
        assert!(matches!(stop_reason, StopReason::EndTurn), "{protocol}");
        assert!(said.contains("permission: yes"), "{protocol}: {said}");
        conversation.close().await.unwrap();
    }
}

/// The count of the transcript of the fake agent following `script` in `protocol`, one turn for
/// each of `prompts`.
async fn count_script(
    protocol: Protocol,
    script: &str,
    prompts: usize,
) -> wf_harness::usage::Count {
    let directory = tempfile::tempdir().unwrap();
    let buffer = SharedBuffer::default();
    let mut conversation = Conversation::start(launch(
        protocol,
        scripted_agent(&directory, script),
        &directory,
        buffer.clone(),
    ))
    .await
    .unwrap();
    for _ in 0..prompts {
        let _ = tokio::time::timeout(DEADLINE, conversation.prompt("go"))
            .await
            .unwrap();
    }
    conversation.close().await.unwrap();
    wf_harness::usage::count(&buffer.entries())
}

#[tokio::test]
async fn usage_and_tool_time_count_the_same_in_v1_and_v2() {
    // Each tool call runs until its turn ends, after the sleep, so that it takes time.
    let script = "tool read\nsubagent helping out\nusage 100 20 0.5\nsh sleep 0.05\nturn\n\
                  tool build\nsh sleep 0.05\nusage 10 5 0.25\nturn\nlimit";
    let [v1, v2] = [
        count_script(Protocol::V1, script, 3).await,
        count_script(Protocol::V2, script, 3).await,
    ];
    for counted in [&v1, &v2] {
        assert_eq!(counted.usage.turns, 3);
        assert_eq!(counted.usage.turns_without_tokens, 1);
        assert_eq!(counted.usage.tool_calls, 2);
        assert_eq!(
            counted.usage.cost,
            std::collections::BTreeMap::from([("USD".into(), 250_000)]),
            "the last cost of the connection"
        );
        assert!(counted.tool_time.total_ms >= 100, "{:?}", counted.tool_time);
        assert!(counted.usage.turn_time_ms >= counted.tool_time.total_ms);
    }
    // Only the clock differs between the two runs.
    let without_time = |counted: &wf_harness::usage::Count| {
        let mut usage = counted.usage.clone();
        usage.turn_time_ms = 0;
        let kinds: Vec<_> = counted.tool_time.by_kind.keys().copied().collect();
        let commands: Vec<_> = counted.tool_time.by_command.keys().cloned().collect();
        (usage, kinds, commands)
    };
    assert_eq!(without_time(&v2), without_time(&v1));
}

/// A background command that runs until the file `release` is in the directory of the session,
/// and ends by itself after half a minute if it never is.
const UNTIL_RELEASED: &str =
    "for tick in $(seq 600); do [ -e release ] && exit 0; sleep 0.05; done";

/// A limit on background work alone that no test reaches.
const NO_LIMIT: Duration = Duration::from_secs(60 * 60);

/// The fake agent following `script` in v2.
async fn start_v2(
    directory: &tempfile::TempDir,
    script: &str,
    transcript: SharedBuffer,
) -> Conversation {
    let conversation = Conversation::start(launch(
        Protocol::V2,
        scripted_agent(directory, script),
        directory,
        transcript,
    ))
    .await
    .unwrap();
    assert_eq!(conversation.protocol(), Protocol::V2);
    conversation
}

#[tokio::test]
async fn a_turn_that_leaves_work_in_the_background_settles_once_it_is_done() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = start_v2(
        &directory,
        &format!("background {UNTIL_RELEASED}\nsay Tests started."),
        SharedBuffer::default(),
    )
    .await;
    let (stop_reason, said) = conversation.reply("test").await.unwrap();
    assert!(matches!(stop_reason, StopReason::EndTurn));
    assert_eq!(said, "Tests started.");
    assert_eq!(
        *conversation.background().borrow(),
        Background::Reported(vec![BackgroundWork {
            kind: BackgroundKind::Terminal,
            title: Some(UNTIL_RELEASED.to_string()),
        }])
    );
    let mut background = conversation.background();
    let settled = {
        let settle = conversation.settle(&[], NO_LIMIT);
        tokio::pin!(settle);
        // The command runs until released: the conversation is not settled.
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut settle)
                .await
                .is_err()
        );
        std::fs::write(directory.path().join("release"), "").unwrap();
        tokio::time::timeout(DEADLINE, settle).await
    };
    assert!(matches!(
        settled.expect("the background work ends").unwrap(),
        Settled::Idle
    ));
    assert_eq!(
        *background.borrow_and_update(),
        Background::Reported(Vec::new())
    );
    conversation.close().await.unwrap();
}

#[tokio::test]
async fn a_turn_the_agent_takes_up_by_itself_is_what_it_settles_with() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = start_v2(
        &directory,
        &format!("background {UNTIL_RELEASED}\nsay Tests started.\nturn\nwake\nsay Tests passed."),
        SharedBuffer::default(),
    )
    .await;
    conversation.reply("test").await.unwrap();
    std::fs::write(directory.path().join("release"), "").unwrap();
    let settled = tokio::time::timeout(DEADLINE, conversation.settle(&[], NO_LIMIT))
        .await
        .expect("the agent's own turn ends")
        .unwrap();
    let Settled::Turn(stop_reason, said) = settled else {
        panic!("a turn, not {settled:?}");
    };
    assert!(matches!(stop_reason, StopReason::EndTurn));
    assert_eq!(said, "Tests passed.");
    // Once that turn is over, nothing runs.
    let settled = tokio::time::timeout(DEADLINE, conversation.settle(&[], NO_LIMIT))
        .await
        .expect("nothing runs")
        .unwrap();
    assert!(matches!(settled, Settled::Idle), "{settled:?}");
    conversation.close().await.unwrap();
}

/// The agent takes up a turn as its background command exits, with a state whose list is empty:
/// once the list says nothing runs, settling waits for that turn, not for nothing.
/// On more than one thread, as the daemon runs, settling sees the list as soon as it is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_empty_list_of_a_turn_the_agent_takes_up_does_not_settle_it_idle() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = start_v2(
        &directory,
        &format!("background {UNTIL_RELEASED}\nturn\nwake\nhang"),
        SharedBuffer::default(),
    )
    .await;
    conversation.reply("test").await.unwrap();
    let mut background = conversation.background();
    std::fs::write(directory.path().join("release"), "").unwrap();
    tokio::time::timeout(DEADLINE, background.wait_for(|work| !work.is_running()))
        .await
        .expect("the background command ends")
        .unwrap();
    // The agent hangs in its own turn: settling waits for it.
    let settled = tokio::time::timeout(Duration::ZERO, conversation.settle(&[], NO_LIMIT)).await;
    assert!(settled.is_err(), "settled with {settled:?}");
    conversation.close().await.unwrap();
}

#[tokio::test]
async fn background_work_that_runs_alone_for_the_limit_is_told_and_can_be_kept() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = start_v2(
        &directory,
        &format!("background {UNTIL_RELEASED}\nsay Server started."),
        SharedBuffer::default(),
    )
    .await;
    conversation.reply("serve").await.unwrap();
    let settled = tokio::time::timeout(
        DEADLINE,
        conversation.settle(&[], Duration::from_millis(50)),
    )
    .await
    .expect("the limit is reached")
    .unwrap();
    let Settled::Lingering(work) = settled else {
        panic!("lingering work, not {settled:?}");
    };
    let server = BackgroundWork {
        kind: BackgroundKind::Terminal,
        title: Some(UNTIL_RELEASED.to_string()),
    };
    assert_eq!(work, std::slice::from_ref(&server));
    // Once kept, the same work does not hold the conversation.
    let settled = tokio::time::timeout(Duration::ZERO, conversation.settle(&[server], NO_LIMIT))
        .await
        .expect("settled at once")
        .unwrap();
    assert!(matches!(settled, Settled::Idle), "{settled:?}");
    conversation.close().await.unwrap();
}

#[tokio::test]
async fn the_limit_on_background_work_does_not_bound_a_turn_the_agent_takes_up() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = start_v2(
        &directory,
        &format!("background {UNTIL_RELEASED}\nturn\nwake\nsh sleep 0.1\nsay Tests passed."),
        SharedBuffer::default(),
    )
    .await;
    conversation.reply("test").await.unwrap();
    let mut background = conversation.background();
    std::fs::write(directory.path().join("release"), "").unwrap();
    tokio::time::timeout(DEADLINE, background.wait_for(|work| !work.is_running()))
        .await
        .expect("the background command ends")
        .unwrap();
    let settled = tokio::time::timeout(DEADLINE, conversation.settle(&[], Duration::ZERO))
        .await
        .expect("the agent's own turn ends")
        .unwrap();
    assert!(
        matches!(&settled, Settled::Turn(_, said) if said == "Tests passed."),
        "{settled:?}"
    );
    conversation.close().await.unwrap();
}

#[tokio::test]
async fn a_turn_the_agent_takes_up_by_itself_counts_with_its_tokens_and_time() {
    let directory = tempfile::tempdir().unwrap();
    let transcript = SharedBuffer::default();
    let mut conversation = start_v2(
        &directory,
        &format!(
            "background {UNTIL_RELEASED}\nusage 100 20 0.5\nturn\n\
             wake\nsubagent helping out\ntool build\nsh sleep 0.05\nusage 10 5 0.75\nturn"
        ),
        transcript.clone(),
    )
    .await;
    conversation.reply("test").await.unwrap();
    std::fs::write(directory.path().join("release"), "").unwrap();
    let settled = tokio::time::timeout(DEADLINE, conversation.settle(&[], NO_LIMIT))
        .await
        .expect("the agent's own turn ends")
        .unwrap();
    assert!(matches!(settled, Settled::Turn(..)), "{settled:?}");
    conversation.close().await.unwrap();
    let counted = wf_harness::usage::count(&transcript.entries());
    assert_eq!(counted.usage.turns, 2);
    assert_eq!(counted.usage.turns_without_tokens, 0);
    assert_eq!(counted.usage.turns_without_cost, 0);
    assert_eq!(
        counted.usage.tokens,
        vec![wf_core::usage::ModelTokens {
            model: None,
            tokens: wf_core::usage::Tokens {
                input: 110,
                output: 25,
                ..Default::default()
            },
        }]
    );
    assert_eq!(counted.usage.tool_calls, 1);
    // The build runs until its turn ends, after the sleep.
    assert!(counted.tool_time.total_ms >= 50, "{:?}", counted.tool_time);
    assert!(counted.usage.turn_time_ms >= counted.tool_time.total_ms);
}

#[tokio::test]
async fn closing_cancels_the_background_work_that_can_be_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let transcript = SharedBuffer::default();
    let mut conversation = start_v2(
        &directory,
        &format!("background echo $$ > pid; {UNTIL_RELEASED}"),
        transcript.clone(),
    )
    .await;
    conversation.reply("test").await.unwrap();
    assert!(conversation.background().borrow().is_running());
    let written = async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(directory.path().join("pid"))
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let pid = tokio::time::timeout(DEADLINE, written)
        .await
        .expect("the background command starts");
    conversation.close().await.unwrap();
    assert_eq!(
        sent_methods(&transcript.entries()).last(),
        Some(&"terminal/cancel")
    );
    let gone = async {
        // SAFETY: signal 0 only asks whether the process is there.
        while unsafe { libc::kill(pid, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(DEADLINE, gone)
        .await
        .expect("the background command is gone");
}

#[tokio::test]
async fn an_agent_that_reports_no_background_work_settles_at_once() {
    for protocol in BOTH {
        let directory = tempfile::tempdir().unwrap();
        let mut conversation = Conversation::start(launch(
            protocol,
            scripted_agent(&directory, "say done"),
            &directory,
            SharedBuffer::default(),
        ))
        .await
        .unwrap();
        conversation.reply("go").await.unwrap();
        assert_eq!(*conversation.background().borrow(), Background::Unreported);
        let settled = tokio::time::timeout(Duration::ZERO, conversation.settle(&[], NO_LIMIT))
            .await
            .expect("settled at once")
            .unwrap();
        assert!(matches!(settled, Settled::Idle), "{protocol}: {settled:?}");
        conversation.close().await.unwrap();
    }
}

/// Prompts the fake agent, which follows `script` in v2, and sends it `further` once it took the
/// first prompt up; what came of each, and the transcript.
async fn prompt_further(
    script: &str,
    further: &str,
) -> (
    Result<(StopReason, String), Error>,
    Result<(), NotInserted>,
    Vec<TranscriptEntry>,
) {
    let directory = tempfile::tempdir().unwrap();
    let transcript = SharedBuffer::default();
    let mut conversation = start_v2(&directory, script, transcript.clone()).await;
    let prompts = further_prompts(&conversation);
    let mut accepted = conversation.accepted();
    let send = async {
        accepted.wait_for(|turns| *turns == 1).await.unwrap();
        prompts.send(further).await
    };
    let (reply, sent) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(conversation.reply("the plan"), send)
    })
    .await
    .expect("the turn ends");
    conversation.close().await.unwrap();
    (reply, sent, transcript.entries())
}

fn further_prompts(conversation: &Conversation) -> FurtherPrompts {
    conversation
        .further_prompts()
        .expect("a v2 agent takes further prompts")
}

fn idle_count(entries: &[TranscriptEntry]) -> usize {
    entries
        .iter()
        .filter(|entry| entry.message["params"]["update"]["state"] == "idle")
        .count()
}

#[tokio::test]
async fn a_further_prompt_is_taken_in_during_the_turn_that_runs() {
    let (reply, sent, entries) = prompt_further(
        "say Working.\nawait-prompt\nsay  Changed.\nusage 10 5 0.5\nturn\nsay another turn",
        "a new plan",
    )
    .await;
    let (stop_reason, said) = reply.unwrap();
    assert!(matches!(stop_reason, StopReason::EndTurn));
    assert_eq!(said, "Working. Changed.", "one turn says both");
    sent.unwrap();
    assert_eq!(idle_count(&entries), 1);
    let counted = wf_harness::usage::count(&entries).usage;
    assert_eq!(counted.turns, 1);
    assert_eq!(counted.turns_without_tokens, 0);
    assert_eq!(counted.tokens[0].tokens.input, 10);
}

#[tokio::test]
async fn a_turn_goes_on_with_a_further_prompt_the_agent_held_until_it_was_idle() {
    let (reply, sent, entries) = prompt_further(
        "hold\nawait-prompt\nsay First.\nusage 100 20 0.5\nturn\n\
         say  Second.\nusage 10 5 0.75\nturn\nsay another turn",
        "a new plan",
    )
    .await;
    let (_, said) = reply.unwrap();
    assert_eq!(said, "First. Second.");
    sent.unwrap();
    assert_eq!(idle_count(&entries), 2);
    let counted = wf_harness::usage::count(&entries).usage;
    assert_eq!(counted.turns, 1, "the turn is counted once");
    assert_eq!(counted.turns_without_tokens, 0);
    assert_eq!(
        (
            counted.tokens[0].tokens.input,
            counted.tokens[0].tokens.output
        ),
        (110, 25),
        "with all it used"
    );
}

#[tokio::test]
async fn a_cancel_drops_the_further_prompt_the_agent_holds() {
    let directory = tempfile::tempdir().unwrap();
    let transcript = SharedBuffer::default();
    let mut conversation = start_v2(
        &directory,
        "hold\nawait-prompt\ntool holds it\nhang",
        transcript.clone(),
    )
    .await;
    let prompts = further_prompts(&conversation);
    let cancel = conversation.cancel();
    let mut accepted = conversation.accepted();
    let send = async {
        accepted.wait_for(|turns| *turns == 1).await.unwrap();
        prompts.send("a new plan").await
    };
    let cancel_once_held = async {
        while !transcript
            .entries()
            .iter()
            .any(|entry| entry.message.to_string().contains("holds it"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    };
    let (reply, sent, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(conversation.reply("the plan"), send, cancel_once_held)
    })
    .await
    .expect("the turn ends");
    assert!(matches!(reply, Ok((StopReason::Cancelled, _))), "{reply:?}");
    assert!(matches!(sent, Err(NotInserted::Refused(_))), "{sent:?}");
    // The cancelled turn is over: it takes no prompt any more.
    let sent = tokio::time::timeout(DEADLINE, prompts.send("too late")).await;
    assert!(matches!(sent, Ok(Err(NotInserted::NoTurn))), "{sent:?}");
    conversation.close().await.unwrap();
    let counted = wf_harness::usage::count(&transcript.entries()).usage;
    assert_eq!(counted.turns, 1);
}

#[tokio::test]
async fn a_turn_the_agent_takes_up_by_itself_takes_a_further_prompt_in() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = start_v2(
        &directory,
        &format!(
            "background {UNTIL_RELEASED}\nturn\nwake\nsay Passed.\nawait-prompt\nsay  Changed."
        ),
        SharedBuffer::default(),
    )
    .await;
    conversation.reply("test").await.unwrap();
    let prompts = further_prompts(&conversation);
    let mut background = conversation.background();
    std::fs::write(directory.path().join("release"), "").unwrap();
    // The state the agent takes the turn up with lists nothing any more.
    let send = async {
        background
            .wait_for(|work| !work.is_running())
            .await
            .unwrap();
        prompts.send("a new plan").await
    };
    let (settled, sent) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(conversation.settle(&[], NO_LIMIT), send)
    })
    .await
    .expect("the agent's own turn ends");
    sent.unwrap();
    assert!(
        matches!(&settled, Ok(Settled::Turn(_, said)) if said == "Passed. Changed."),
        "{settled:?}"
    );
    conversation.close().await.unwrap();
}

#[tokio::test]
async fn a_further_prompt_while_only_background_work_runs_begins_a_turn() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = start_v2(
        &directory,
        &format!("background {UNTIL_RELEASED}\nsay Started.\nturn\nsay Changed."),
        SharedBuffer::default(),
    )
    .await;
    conversation.reply("test").await.unwrap();
    let prompts = further_prompts(&conversation);
    let (settled, sent) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(
            conversation.settle(&[], NO_LIMIT),
            prompts.send("a new plan")
        )
    })
    .await
    .expect("the turn ends");
    sent.unwrap();
    assert!(
        matches!(&settled, Ok(Settled::Turn(_, said)) if said == "Changed."),
        "{settled:?}"
    );
    conversation.close().await.unwrap();
}

#[tokio::test]
async fn a_v1_agent_takes_no_further_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let conversation = Conversation::start(launch(
        Protocol::V1,
        fake_agent(),
        &directory,
        SharedBuffer::default(),
    ))
    .await
    .unwrap();
    assert!(conversation.further_prompts().is_none());
    conversation.close().await.unwrap();
}
