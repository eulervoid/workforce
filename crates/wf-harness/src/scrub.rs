//! Scrubbing the entries of a transcript before they are written.
//!
//! An agent sends its text, and the output of its tools, in chunks that may cut a key in two, so
//! that neither half looks like one. The end of such a text is therefore held back until its line
//! is whole, or until something else happens in the session.

use std::sync::Arc;

use data_encoding::BASE64;
use serde_json::Value;
use wf_scrub::{ScrubCounts, Scrubber};

use crate::transcript::{Direction, TranscriptEntry, TranscriptLine};

/// Fields of ACP that hold no text but an id, a state or a choice, by which wf reads a
/// transcript. They stay as they are, also when a known value is the same, such as the name of a
/// model an environment variable sets.
const PROTOCOL_FIELDS: &[&str] = &[
    "compactionId",
    "configId",
    "currentValue",
    "id",
    "jsonrpc",
    "kind",
    "messageId",
    "method",
    "model",
    "optionId",
    "parentToolUseId",
    "role",
    "sessionId",
    "sessionUpdate",
    "state",
    "status",
    "stopReason",
    "terminalId",
    "toolCallId",
    "type",
    "value",
];

/// Fields of ACP whose content is the tool's, so that a name in [`PROTOCOL_FIELDS`] means nothing
/// below them.
const TOOL_FIELDS: &[&str] = &["rawInput", "rawOutput", "toolResponse"];

/// Updates that come at any time and do not interrupt a text.
const ASIDE: &[&str] = &[
    "available_commands_update",
    "config_option_update",
    "current_mode_update",
    "session_info_update",
    "usage_update",
];

/// Turns the entries of a transcript into its lines, scrubbed.
pub(crate) struct EntryScrubber {
    scrubber: Arc<Scrubber>,
    held: Vec<Held>,
}

/// The end of a text that is not written yet.
struct Held {
    text: TextId,
    /// The entry its last chunk came in, which it is written in.
    entry: TranscriptEntry,
    bytes: Vec<u8>,
}

/// A text that comes in chunks.
#[derive(PartialEq)]
struct TextId {
    session: Value,
    kind: TextKind,
}

#[derive(PartialEq)]
enum TextKind {
    /// What the agent says or thinks: the kind of update, and the message.
    Prose {
        update: String,
        message: Value,
    },
    ToolContent {
        call: Value,
    },
    Terminal {
        terminal: Value,
    },
    CompactionSummary {
        compaction: Value,
    },
}

impl TextKind {
    fn is_prose(&self) -> bool {
        match self {
            TextKind::Prose { .. } => true,
            TextKind::ToolContent { .. }
            | TextKind::Terminal { .. }
            | TextKind::CompactionSummary { .. } => false,
        }
    }

    /// Where `update` has the chunk.
    fn chunk<'a>(&self, update: &'a mut Value) -> &'a mut Value {
        match self {
            TextKind::Prose { .. } | TextKind::CompactionSummary { .. } => {
                &mut update["content"]["text"]
            }
            TextKind::ToolContent { .. } => &mut update["content"]["content"]["text"],
            TextKind::Terminal { .. } => &mut update["data"],
        }
    }

    /// The bytes of the chunk `written`, which a terminal's are in base64.
    fn decode(&self, written: &str) -> Option<Vec<u8>> {
        match self {
            TextKind::Prose { .. }
            | TextKind::ToolContent { .. }
            | TextKind::CompactionSummary { .. } => Some(written.as_bytes().to_vec()),
            TextKind::Terminal { .. } => BASE64.decode(written.as_bytes()).ok(),
        }
    }

    fn encode(&self, bytes: &[u8]) -> String {
        match self {
            TextKind::Prose { .. }
            | TextKind::ToolContent { .. }
            | TextKind::CompactionSummary { .. } => String::from_utf8_lossy(bytes).into_owned(),
            TextKind::Terminal { .. } => BASE64.encode(bytes),
        }
    }
}

impl EntryScrubber {
    pub(crate) fn new(scrubber: Arc<Scrubber>) -> Self {
        Self {
            scrubber,
            held: Vec::new(),
        }
    }

    /// The lines to write now that `entry` came: none when it is held back whole.
    pub(crate) fn take(&mut self, mut entry: TranscriptEntry) -> Vec<TranscriptLine> {
        let Some((text, chunk)) = chunk_of(&entry) else {
            let mut lines = if is_aside(&entry) {
                Vec::new()
            } else {
                self.release()
            };
            lines.push(self.scrub(entry));
            return lines;
        };
        let mut lines = Vec::new();
        if text.kind.is_prose() {
            // The prose before it is over; a reader has them in this order.
            lines = self.release_if(|held| {
                held.kind.is_prose() && held.session == text.session && *held != text
            });
        }
        let is_empty = chunk.is_empty();
        let mut bytes = match self.held.iter().position(|held| held.text == text) {
            Some(index) => self.held.remove(index).bytes,
            None => Vec::new(),
        };
        bytes.extend(chunk);
        let rest = bytes.split_off(complete_length(&bytes));
        if !bytes.is_empty() || is_empty {
            set_chunk(&mut entry, &text.kind, &bytes);
            lines.push(self.scrub(entry.clone()));
        }
        if !rest.is_empty() {
            self.held.push(Held {
                text,
                entry,
                bytes: rest,
            });
        }
        lines
    }

    /// The lines of all that is held back, when no more of it comes.
    pub(crate) fn release(&mut self) -> Vec<TranscriptLine> {
        self.release_if(|_| true)
    }

    fn release_if(&mut self, is_over: impl Fn(&TextId) -> bool) -> Vec<TranscriptLine> {
        let (over, held) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|held| is_over(&held.text));
        self.held = held;
        let over: Vec<Held> = over;
        over.into_iter()
            .map(
                |Held {
                     text,
                     mut entry,
                     bytes,
                 }| {
                    set_chunk(&mut entry, &text.kind, &bytes);
                    self.scrub(entry)
                },
            )
            .collect()
    }

    fn scrub(&self, mut entry: TranscriptEntry) -> TranscriptLine {
        let mut scrubbed = ScrubCounts::default();
        if let Some(data) = terminal_data(&mut entry.message)
            && let Some(bytes) = data.as_str().and_then(|data| {
                // Only so far as it is one: an output that is no base64 is scrubbed as it is.
                BASE64.decode(data.as_bytes()).ok()
            })
        {
            let mut output = String::from_utf8_lossy(&bytes).into_owned();
            let counts = self.scrubber.scrub(&mut output);
            if !counts.is_empty() {
                *data = BASE64.encode(output.as_bytes()).into();
                scrubbed.add(counts);
            }
        }
        scrub_value(
            &self.scrubber,
            &mut entry.message,
            Fields::Acp,
            &mut scrubbed,
        );
        TranscriptLine { entry, scrubbed }
    }
}

/// Whose fields a part of a message has.
#[derive(Clone, Copy)]
enum Fields {
    Acp,
    Tool,
}

fn scrub_value(scrubber: &Scrubber, value: &mut Value, fields: Fields, scrubbed: &mut ScrubCounts) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
        Value::String(text) => scrubbed.add(scrubber.scrub(text)),
        Value::Array(values) => {
            for value in values {
                scrub_value(scrubber, value, fields, scrubbed);
            }
        }
        Value::Object(object) => {
            // The names too: a tool may map paths to changes.
            for (mut name, mut value) in std::mem::take(object) {
                let is_protocol = match fields {
                    Fields::Acp => value.is_string() && PROTOCOL_FIELDS.contains(&name.as_str()),
                    Fields::Tool => false,
                };
                if !is_protocol {
                    let below = if TOOL_FIELDS.contains(&name.as_str()) {
                        Fields::Tool
                    } else {
                        fields
                    };
                    scrub_value(scrubber, &mut value, below, scrubbed);
                    scrubbed.add(scrubber.scrub(&mut name));
                }
                object.insert(name, value);
            }
        }
    }
}

/// The `session/update` in `entry`, if it is one of the agent.
fn update_of(entry: &TranscriptEntry) -> Option<&Value> {
    match entry.direction {
        Direction::FromAgent => (entry.message["method"] == "session/update")
            .then(|| &entry.message["params"]["update"]),
        Direction::ToAgent | Direction::AgentLog | Direction::Wf => None,
    }
}

/// Whether `entry` says nothing of how a text goes on, so that it does not end one.
fn is_aside(entry: &TranscriptEntry) -> bool {
    match entry.direction {
        Direction::AgentLog => true,
        // One may come while the agent writes, which goes on with its text (v2).
        Direction::ToAgent => entry.message["method"] == "session/prompt",
        Direction::FromAgent | Direction::Wf => update_of(entry)
            .and_then(|update| update["sessionUpdate"].as_str())
            .is_some_and(|kind| ASIDE.contains(&kind)),
    }
}

/// The text `entry` brings a chunk of, and the chunk, if it brings one.
fn chunk_of(entry: &TranscriptEntry) -> Option<(TextId, Vec<u8>)> {
    let update = update_of(entry)?;
    let (kind, chunk) = match update["sessionUpdate"].as_str()? {
        name @ ("agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk") => (
            TextKind::Prose {
                update: name.to_owned(),
                message: update["messageId"].clone(),
            },
            &update["content"]["text"],
        ),
        "tool_call_content_chunk" => (
            TextKind::ToolContent {
                call: update["toolCallId"].clone(),
            },
            &update["content"]["content"]["text"],
        ),
        "terminal_output_chunk" => (
            TextKind::Terminal {
                terminal: update["terminalId"].clone(),
            },
            &update["data"],
        ),
        "compaction_summary_chunk" => (
            TextKind::CompactionSummary {
                compaction: update["compactionId"].clone(),
            },
            &update["content"]["text"],
        ),
        _ => return None,
    };
    let chunk = kind.decode(chunk.as_str()?)?;
    let session = entry.message["params"]["sessionId"].clone();
    Some((TextId { session, kind }, chunk))
}

fn set_chunk(entry: &mut TranscriptEntry, kind: &TextKind, bytes: &[u8]) {
    *kind.chunk(&mut entry.message["params"]["update"]) = kind.encode(bytes).into();
}

/// The output of a terminal in `message`, which is in base64.
fn terminal_data(message: &mut Value) -> Option<&mut Value> {
    let update = message.pointer_mut("/params/update")?;
    match update["sessionUpdate"].as_str()? {
        "terminal_output_chunk" => update.get_mut("data"),
        "terminal_update" => update.pointer_mut("/output/data"),
        _ => None,
    }
}

/// [`Scrubber::complete_length`] of `bytes`, which may end within a character.
fn complete_length(bytes: &[u8]) -> usize {
    let lines = bytes
        .iter()
        .rposition(|byte| matches!(byte, b'\n' | b'\r'))
        .map_or(0, |at| at + 1);
    match std::str::from_utf8(&bytes[..lines]) {
        Ok(text) => Scrubber::complete_length(text),
        Err(_) => lines,
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use serde_json::json;
    use wf_scrub::{KnownValue, ScrubRules};

    use super::*;

    const SECRET: &str = "[A_KEY]";

    /// Knows the value `0123456789abcdef`.
    fn scrubber() -> EntryScrubber {
        EntryScrubber::new(Arc::new(Scrubber::new(ScrubRules {
            known: vec![KnownValue {
                kind: "A_KEY".to_string(),
                value: "0123456789abcdef".to_string(),
            }],
            ..ScrubRules::default()
        })))
    }

    fn update(update: Value) -> TranscriptEntry {
        TranscriptEntry {
            at: Timestamp::UNIX_EPOCH,
            direction: Direction::FromAgent,
            message: json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": update}}),
        }
    }

    fn said(text: &str) -> TranscriptEntry {
        update(
            json!({"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": {"type": "text", "text": text}}),
        )
    }

    fn printed(bytes: &[u8]) -> TranscriptEntry {
        update(
            json!({"sessionUpdate": "terminal_output_chunk", "terminalId": "t", "data": BASE64.encode(bytes)}),
        )
    }

    /// The updates written once all of `entries` came and the conversation ended.
    fn written(entries: impl IntoIterator<Item = TranscriptEntry>) -> Vec<Value> {
        let mut scrubber = scrubber();
        let mut lines: Vec<TranscriptLine> = entries
            .into_iter()
            .flat_map(|entry| scrubber.take(entry))
            .collect();
        lines.extend(scrubber.release());
        lines
            .into_iter()
            .map(|line| line.entry.message["params"]["update"].clone())
            .collect()
    }

    fn prose(updates: &[Value]) -> String {
        updates
            .iter()
            .filter_map(|update| update["content"]["text"].as_str())
            .collect()
    }

    #[test]
    fn a_key_cut_by_chunks_is_scrubbed_also_around_an_update_aside() {
        let updates = written([
            said("The key is 01234567"),
            update(json!({"sessionUpdate": "usage_update", "used": 1, "size": 2})),
            said("89abcdef, as\nyou"),
            said(" see."),
        ]);
        assert_eq!(
            prose(&updates),
            format!("The key is {SECRET}, as\nyou see.")
        );
    }

    #[test]
    fn a_key_cut_by_the_chunks_of_a_compaction_summary_is_scrubbed_but_not_the_id() {
        // An id that is the known value itself.
        let id = "0123456789abcdef";
        let summarized = |text: &str| {
            update(json!({
                "sessionUpdate": "compaction_summary_chunk",
                "compactionId": id,
                "content": {"type": "text", "text": text},
            }))
        };
        let updates = written([
            summarized("The key is 01234567"),
            summarized("89abcdef, as\nyou"),
            summarized(" see."),
        ]);
        assert_eq!(
            prose(&updates),
            format!("The key is {SECRET}, as\nyou see.")
        );
        assert!(updates.iter().all(|update| update["compactionId"] == id));
    }

    #[test]
    fn a_key_cut_by_chunks_is_scrubbed_also_around_a_further_prompt() {
        let prompt = TranscriptEntry {
            direction: Direction::ToAgent,
            message: json!({"id": 2, "method": "session/prompt", "params": {}}),
            ..said("")
        };
        let updates = written([said("The key is 01234567"), prompt, said("89abcdef.")]);
        assert_eq!(prose(&updates), format!("The key is {SECRET}."));
    }

    #[test]
    fn text_is_written_line_by_line_and_before_what_comes_after_it() {
        let mut scrubber = scrubber();
        let mut take = |entry| {
            let lines = scrubber.take(entry);
            let updates: Vec<Value> = lines
                .into_iter()
                .map(|line| line.entry.message["params"]["update"].clone())
                .collect();
            updates
        };
        assert!(take(said("one")).is_empty());
        assert_eq!(prose(&take(said(" line\ntwo"))), "one line\n");
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "ls"});
        let updates = take(update(call.clone()));
        assert_eq!(prose(&updates), "two");
        assert_eq!(updates[1], call);
    }

    #[test]
    fn the_output_of_a_terminal_is_scrubbed_in_its_base64() {
        // Cut within the key and within a character.
        let output = "é 0123456789abcdef\né".as_bytes();
        let updates = written([
            printed(&output[..9]),
            printed(&output[9..output.len() - 1]),
            printed(&output[output.len() - 1..]),
        ]);
        let bytes: Vec<u8> = updates
            .iter()
            .flat_map(|update| {
                BASE64
                    .decode(update["data"].as_str().unwrap().as_bytes())
                    .unwrap()
            })
            .collect();
        assert_eq!(String::from_utf8(bytes).unwrap(), format!("é {SECRET}\né"));

        let whole = update(
            json!({"sessionUpdate": "terminal_update", "terminalId": "t", "output": {"data": BASE64.encode(output)}}),
        );
        let updates = written([whole]);
        assert_eq!(
            BASE64
                .decode(updates[0]["output"]["data"].as_str().unwrap().as_bytes())
                .unwrap(),
            format!("é {SECRET}\né").as_bytes()
        );
    }

    #[test]
    fn what_wf_reads_a_transcript_by_stays_and_what_a_tool_gets_is_scrubbed_whole() {
        let key = "0123456789abcdef";
        let updates = written([update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": key,
            "title": format!("curl {key}"),
            "rawInput": {"id": key, "headers": [key], key: 1},
        }))]);
        assert_eq!(
            updates,
            [json!({
                "sessionUpdate": "tool_call",
                "toolCallId": key,
                "title": format!("curl {SECRET}"),
                "rawInput": {"id": SECRET, "headers": [SECRET], SECRET: 1},
            })]
        );
    }

    #[test]
    fn a_line_counts_what_was_scrubbed_from_it() {
        let mut scrubber = scrubber();
        let lines = scrubber.take(TranscriptEntry {
            at: Timestamp::UNIX_EPOCH,
            direction: Direction::AgentLog,
            message: "0123456789abcdef 0123456789abcdef".into(),
        });
        let counts: Vec<_> = lines[0].scrubbed.iter().collect();
        assert_eq!(counts, [("A_KEY", 2)]);
        assert_eq!(lines[0].entry.message, format!("{SECRET} {SECRET}"));
    }
}
