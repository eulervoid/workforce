use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use agent_client_protocol::LineDirection;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use wf_core::id::SessionId;
use wf_scrub::{ScrubCounts, Scrubber};

use crate::scrub::EntryScrubber;

/// Which side of the connection a transcript line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    ToAgent,
    FromAgent,
    AgentLog,
    /// Written by wf itself, not crossing the connection: who answered a permission request, or
    /// which session the conversation is continued from.
    Wf,
}

impl From<LineDirection> for Direction {
    fn from(direction: LineDirection) -> Self {
        match direction {
            LineDirection::Stdin => Direction::ToAgent,
            LineDirection::Stdout => Direction::FromAgent,
            LineDirection::Stderr => Direction::AgentLog,
        }
    }
}

/// What one line of a transcript file says. `message` is the JSON-RPC message as sent or received, or a
/// JSON string for lines that are not JSON, such as the agent's stderr.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub at: Timestamp,
    pub direction: Direction,
    pub message: Value,
}

impl TranscriptEntry {
    /// `{"toolCallId": ..., "decision": {"permission": "allow", "by": {"kind": "rules"}, ...}}`:
    /// the decision on the permission request for the tool call `tool_call`, `null` when the
    /// request names none.
    pub fn decision(
        at: Timestamp,
        tool_call: Option<&str>,
        decision: &crate::permission::Decision,
    ) -> Self {
        TranscriptEntry {
            at,
            direction: Direction::Wf,
            message: serde_json::json!({ "toolCallId": tool_call, "decision": decision }),
        }
    }

    /// `{"domain": {"host": "docs.rs", "port": 443}, "decision": {"permission": "allow", ...}}`:
    /// the decision on a domain the sandbox does not list. Without one, the connection was
    /// refused as nobody had decided yet, and `decision` is `null`.
    pub fn domain(
        at: Timestamp,
        domain: &crate::permission::Domain,
        decision: Option<&crate::permission::Decision>,
    ) -> Self {
        TranscriptEntry {
            at,
            direction: Direction::Wf,
            message: serde_json::json!({ "domain": domain, "decision": decision }),
        }
    }

    /// `{"continues": "<session>"}`: the session goes on in the conversation the agent had in
    /// `session`.
    pub fn continues(at: Timestamp, session: SessionId) -> Self {
        TranscriptEntry {
            at,
            direction: Direction::Wf,
            message: serde_json::json!({ "continues": session }),
        }
    }

    pub fn from_line(at: Timestamp, direction: Direction, line: &str) -> Self {
        let message = match direction {
            Direction::AgentLog | Direction::Wf => Value::String(line.to_owned()),
            Direction::ToAgent | Direction::FromAgent => {
                serde_json::from_str(line).unwrap_or_else(|_| Value::String(line.to_owned()))
            }
        };
        TranscriptEntry {
            at,
            direction,
            message,
        }
    }
}

/// One line of a transcript file: an entry, and what was scrubbed from it before it was written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptLine {
    #[serde(flatten)]
    pub entry: TranscriptEntry,
    #[serde(default, skip_serializing_if = "ScrubCounts::is_empty")]
    pub scrubbed: ScrubCounts,
}

/// What was scrubbed from all lines of `transcript`. A line that is none, as the last one of a
/// daemon that stopped while writing it, is left out.
pub fn scrubbed_in(transcript: impl BufRead) -> io::Result<ScrubCounts> {
    #[derive(Deserialize)]
    struct Counted {
        #[serde(default)]
        scrubbed: ScrubCounts,
    }
    let mut counts = ScrubCounts::default();
    for line in transcript.lines() {
        if let Ok(Counted { scrubbed }) = serde_json::from_str(&line?) {
            counts.add(scrubbed);
        }
    }
    Ok(counts)
}

/// Appends entries to a writer, scrubbed, one JSON object per line, flushed so that a reader can
/// follow. The first write failure is kept and the entries after it are dropped.
pub(crate) struct TranscriptWriter<W: Write> {
    state: Mutex<WriterState<W>>,
    /// Turns true at the first write failure.
    failed: watch::Sender<bool>,
}

struct WriterState<W: Write> {
    writer: W,
    scrubber: EntryScrubber,
    failure: Option<io::Error>,
}

impl<W: Write> TranscriptWriter<W> {
    pub(crate) fn new(writer: W, scrubber: Arc<Scrubber>) -> Self {
        TranscriptWriter {
            state: Mutex::new(WriterState {
                writer,
                scrubber: EntryScrubber::new(scrubber),
                failure: None,
            }),
            failed: watch::Sender::new(false),
        }
    }

    /// Turns true once a write has failed.
    pub(crate) fn failed(&self) -> watch::Receiver<bool> {
        self.failed.subscribe()
    }

    pub(crate) fn record(&self, entry: TranscriptEntry) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let lines = state.scrubber.take(entry);
        state.write(&lines);
        if state.failure.is_some() {
            self.failed.send_replace(true);
        }
    }

    /// Writes what is held back, and says whether all was written.
    pub(crate) fn finish(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.write_held();
        match state.failure.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl<W: Write> WriterState<W> {
    fn write(&mut self, lines: &[TranscriptLine]) {
        for line in lines {
            if self.failure.is_some() {
                return;
            }
            let result = serde_json::to_vec(line)
                .map_err(io::Error::from)
                .and_then(|mut line| {
                    line.push(b'\n');
                    self.writer.write_all(&line)
                })
                .and_then(|()| self.writer.flush());
            self.failure = result.err();
        }
    }

    fn write_held(&mut self) {
        let held = self.scrubber.release();
        self.write(&held);
    }
}

/// An agent that is given up is not waited for, so nothing finishes its transcript.
impl<W: Write> Drop for WriterState<W> {
    fn drop(&mut self) {
        self.write_held();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_lines_are_kept_as_json_and_other_lines_as_strings() {
        let at = Timestamp::UNIX_EPOCH;
        let request = TranscriptEntry::from_line(at, Direction::ToAgent, r#"{"id":1}"#);
        assert_eq!(request.message["id"], 1);
        let noise = TranscriptEntry::from_line(at, Direction::FromAgent, "starting up");
        assert_eq!(noise.message, Value::String("starting up".into()));
        let log = TranscriptEntry::from_line(at, Direction::AgentLog, r#"{"id":1}"#);
        assert_eq!(log.message, Value::String(r#"{"id":1}"#.into()));
    }

    /// A file that outlives its writer.
    #[derive(Clone, Default)]
    struct File(Arc<Mutex<Vec<u8>>>);

    impl Write for File {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl File {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    #[test]
    fn entries_round_trip_through_lines() {
        let file = File::default();
        let writer = TranscriptWriter::new(file.clone(), Arc::default());
        let entry = TranscriptEntry::from_line(Timestamp::UNIX_EPOCH, Direction::ToAgent, "{}");
        writer.record(entry.clone());
        writer.finish().unwrap();
        let text = file.text();
        assert!(text.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<TranscriptEntry>(text.trim()).unwrap(),
            entry
        );
    }

    #[test]
    fn what_is_held_back_is_written_when_the_agent_is_given_up() {
        let file = File::default();
        let writer = TranscriptWriter::new(file.clone(), Arc::default());
        let said = r#"{"method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ask ann@lovelace.dev"}}}}"#;
        writer.record(TranscriptEntry::from_line(
            Timestamp::UNIX_EPOCH,
            Direction::FromAgent,
            said,
        ));
        assert_eq!(file.text(), "");
        drop(writer);
        let text = file.text();
        assert!(text.contains("ask [EMAIL]"), "{text}");
        let counts = scrubbed_in(text.as_bytes()).unwrap();
        assert_eq!(counts.iter().collect::<Vec<_>>(), [("EMAIL", 1)]);
    }
}
