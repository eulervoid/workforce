//! A transcript in ACP v2 reads as the v1 one of the same script. The fake agent runs the script
//! in each version through wf's harness, and `wf session watch` draws both alike: once they are
//! finished, and while a permission request waits.

mod common;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use tokio::sync::{Semaphore, mpsc};
use wf_cli::transcript::{Format, Printer, Session, Verbosity};
use wf_harness::{
    AcpAgentConfig, BoxFuture, Conversation, Decider, Decision, Direction, Launch, Opening,
    Permission, PermissionRequest, Permissions, Protocol, TranscriptEntry,
};

/// Bounds each wait on the agent, so that a hang fails.
const DEADLINE: Duration = Duration::from_secs(20);

/// A message, a call that never finishes, a command that is allowed and an edit that is denied,
/// then a second turn.
const SCRIPT: &str = "\
say Working on it.
tool Read notes
permission cargo test
permission
turn
say Second turn.";

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Buffer {
    fn entries(&self) -> Vec<TranscriptEntry> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Denies the edit and allows the rest, each once `release` has a permit for it, after saying on
/// `asked` that it was asked.
struct Gate {
    asked: mpsc::UnboundedSender<()>,
    release: Arc<Semaphore>,
}

impl Permissions for Gate {
    fn decide(&self, request: PermissionRequest) -> BoxFuture<'_, Decision> {
        Box::pin(async move {
            let _ = self.asked.send(());
            self.release.acquire().await.unwrap().forget();
            let permission = if request.title == "Edit file" {
                Permission::Deny
            } else {
                Permission::Allow
            };
            Decision {
                permission,
                by: Decider::Rules,
                reason: None,
            }
        })
    }
}

struct Run {
    conversation: Conversation,
    transcript: Buffer,
    asked: mpsc::UnboundedReceiver<()>,
    release: Arc<Semaphore>,
    _directory: tempfile::TempDir,
}

/// Starts the fake agent on `script` in `protocol`, with no permission released yet.
async fn start(protocol: Protocol, script: &str) -> Run {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("script.txt");
    std::fs::write(&path, script).unwrap();
    let agent =
        AcpAgentConfig::new(common::fake_agent()).env("FAKE_AGENT_SCRIPT", path.to_string_lossy());
    let (asked_sender, asked) = mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let transcript = Buffer::default();
    let conversation = Conversation::start(Launch {
        agent,
        protocol,
        opening: Opening::New,
        model: None,
        directory: directory.path().to_path_buf(),
        permissions: Arc::new(Gate {
            asked: asked_sender,
            release: Arc::clone(&release),
        }),
        transcript: transcript.clone(),
        scrubber: Default::default(),
        silence_limit: DEADLINE,
    })
    .await
    .unwrap();
    assert_eq!(conversation.protocol(), protocol);
    Run {
        conversation,
        transcript,
        asked,
        release,
        _directory: directory,
    }
}

/// What `wf session watch --raw` prints of `entries`, all at one time, so that two runs compare.
/// The agent's standard error is left out: where its lines fall among those of its standard
/// output is a race between two pipes.
fn watch(entries: &[TranscriptEntry], verbosity: Verbosity, session: Session) -> String {
    let mut printer = Printer::new("coder", 100, Format::Raw, verbosity, TimeZone::UTC);
    let mut out = String::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.direction != Direction::AgentLog)
    {
        let entry = TranscriptEntry {
            at: Timestamp::UNIX_EPOCH,
            ..entry.clone()
        };
        out.push_str(&printer.render(&entry));
    }
    out.push_str(&printer.finish(session));
    out
}

/// The transcript of the whole script, every permission released.
async fn finished(protocol: Protocol, script: &str, prompts: usize) -> Vec<TranscriptEntry> {
    let mut run = start(protocol, script).await;
    run.release.add_permits(Semaphore::MAX_PERMITS);
    for prompt in 0..prompts {
        tokio::time::timeout(
            DEADLINE,
            run.conversation.prompt(format!("Prompt {prompt}")),
        )
        .await
        .expect("the turn ends")
        .unwrap();
    }
    run.conversation.close().await.unwrap();
    run.transcript.entries()
}

#[tokio::test]
async fn a_finished_v2_transcript_reads_as_the_v1_one() {
    let v1 = finished(Protocol::V1, SCRIPT, 2).await;
    let v2 = finished(Protocol::V2, SCRIPT, 2).await;
    for verbosity in [Verbosity::Abridged, Verbosity::Full] {
        let read = |entries| watch(entries, verbosity, Session::Ended);
        assert_eq!(read(&v1), read(&v2));
    }
    let v2 = watch(&v2, Verbosity::Abridged, Session::Ended);
    for expected in [
        "Working on it.",
        "· Tool  Read notes",
        "· Run  cargo test  allowed by rules",
        "✗ Tool  Edit file  denied by rules",
        "permission: no",
        "Second turn.",
    ] {
        assert!(v2.contains(expected), "{expected}:\n{v2}");
    }
    let footers = v2.lines().filter(|line| line.starts_with("finished"));
    assert_eq!(footers.count(), 2, "{v2}");
}

#[tokio::test]
async fn a_live_v2_transcript_shows_its_open_calls_and_the_request_that_waits_as_v1_does() {
    let mut read = Vec::new();
    for protocol in [Protocol::V1, Protocol::V2] {
        let Run {
            mut conversation,
            transcript,
            mut asked,
            release,
            _directory,
        } = start(protocol, SCRIPT).await;
        let turn = tokio::spawn(async move {
            let stop = conversation.prompt("Prompt").await;
            (conversation, stop)
        });
        tokio::time::timeout(DEADLINE, asked.recv())
            .await
            .expect("the agent asks");
        read.push(watch(
            &transcript.entries(),
            Verbosity::Abridged,
            Session::Live,
        ));
        release.add_permits(Semaphore::MAX_PERMITS);
        let (conversation, stop) = tokio::time::timeout(DEADLINE, turn)
            .await
            .expect("the turn ends")
            .unwrap();
        stop.unwrap();
        conversation.close().await.unwrap();
    }
    let [v1, v2] = &read[..] else {
        unreachable!("one for each version");
    };
    assert_eq!(v1, v2);
    assert!(v2.contains("… Tool  Read notes"), "{v2}");
    assert!(
        v2.contains("… Run  cargo test") && v2.contains("waiting for permission"),
        "{v2}"
    );
}

#[tokio::test]
async fn a_v2_subagent_shows_folded_under_its_line() {
    let entries = finished(Protocol::V2, "subagent Looking around.\nsay Done.", 1).await;
    let abridged = watch(&entries, Verbosity::Abridged, Session::Ended);
    assert!(abridged.contains("✓ Subagent  Helper"), "{abridged}");
    assert!(!abridged.contains("Looking around."), "{abridged}");
    assert!(abridged.contains("Done."), "{abridged}");
    let full = watch(&entries, Verbosity::Full, Session::Ended);
    assert!(full.contains("\n    Looking around.\n"), "{full}");
}
