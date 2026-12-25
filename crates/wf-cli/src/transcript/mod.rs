//! ACP transcripts, read as turns: what wf told the agent, then what the agent did, closed by a
//! footer.
//!
//! [`Transcript`] folds the entries of a transcript file into blocks that no longer change, save a
//! compaction, which stays where it began, and an open tail that still does: the paragraph the
//! agent is writing, the tool calls that have not finished and the subagents still at work. [`Layout`] draws a block or the tail for a width; the
//! append-only [`Printer`] of `wf session watch` and the dashboard both draw with it.
//!
//! ACP v1 and v2 lines fold into the same blocks, each read by its shape, so the fold needs no
//! version: a v2 turn ends with an `idle` state rather than with the answer to its prompt, calls
//! and messages are upserts by their id, a diff is structured, a permission request has a title
//! and a subject, a prompt may come while a turn runs and is part of it, and a subagent is a session of its own whose updates come on the connection of
//! its parent.

mod compaction;
mod content;
mod file;
mod layout;
mod printer;

use std::collections::{HashMap, HashSet, VecDeque};

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};
use wf_core::id::SessionId;
use wf_core::session::{ChangedFile, GitOid, SnapshotChanges};
use wf_harness::{
    Answer, Decision, Direction, Domain, Permission, TranscriptEntry, TurnEnd, UsageUpdate,
};

pub use crate::markdown::WideTables;
pub use compaction::{Compaction, CompactionStatus};
pub use content::{CallContent, EditChange, FileEdit};
pub use file::Reader;
pub use layout::{Format, Layout, Spacing, Verbosity, background_line, call_line, terminal_width};
pub use printer::{Printer, Session};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thinking {
    Message,
    Thought,
}

/// Who wrote a prompt: the first one of a new conversation is the brief, wf sends the later ones
/// to keep the session going or while a turn runs, and an agent prompts the subagents it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompter {
    Brief,
    Wf,
    /// wf, into a turn that ran (v2): it starts no turn of its own.
    WfDuringTurn,
    Agent,
}

/// Agent text that is not a whole paragraph yet: markdown can span chunks.
#[derive(Clone, Debug)]
pub struct Prose {
    pub kind: Thinking,
    /// The agent's id for the message the text is from, when it gives one.
    message: Option<String>,
    pub text: String,
    /// When the last chunk came.
    pub at: Timestamp,
    /// Counts the paragraphs of the transcript, so a reader that showed part of an open one knows
    /// it again once it is finished.
    pub paragraph: usize,
}

#[derive(Clone, Debug)]
pub enum Asked {
    Not,
    Waiting,
    Answered(Decision),
}

/// How a call ended.
#[derive(Clone, Debug)]
pub enum Outcome {
    /// By the time of its last update.
    Completed(Timestamp),
    Failed(Timestamp),
    /// Its permission request was denied, so it never ran.
    Denied,
    /// It was a permission request that named no call of the agent (v2), and it was allowed.
    Allowed,
    /// The turn or the session ended while it was still open, or the agent cancelled it.
    Unfinished,
}

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    /// The tool's own name when the agent gives one, such as `Bash`, otherwise its kind.
    pub name: String,
    pub title: String,
    /// When the call started running: when it was made, or when its permission request was
    /// answered.
    pub since: Timestamp,
    pub content: Vec<CallContent>,
    pub asked: Asked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug)]
pub struct PlanEntry {
    pub status: PlanStatus,
    pub content: String,
}

/// Why the agent ended its turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    Cancelled,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    /// A reason ACP does not name.
    Other(String),
}

impl StopReason {
    fn parse(reason: &str) -> Self {
        match reason {
            "end_turn" => Self::EndTurn,
            "cancelled" => Self::Cancelled,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// How a subagent ended.
#[derive(Clone, Debug)]
pub enum SubagentEnd {
    /// It went idle for `reason`, after `elapsed`.
    Stopped {
        reason: StopReason,
        elapsed: SignedDuration,
    },
    /// It went idle because something failed.
    Failed {
        message: String,
        elapsed: SignedDuration,
    },
    /// The session ended while it was still at work.
    Unfinished,
}

/// How grave a notice is, as the agent says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
    /// A severity ACP does not name.
    Other(String),
}

impl Severity {
    fn parse(severity: &str) -> Self {
        match severity {
            "info" => Self::Info,
            "warning" => Self::Warning,
            "error" => Self::Error,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// A part of the transcript that no longer changes, save [`Block::Compaction`].
#[derive(Clone, Debug)]
pub enum Block {
    /// The session goes on in the conversation the agent had in `session`.
    Continues {
        session: SessionId,
    },
    /// The sandbox was asked for a domain it does not list. Without a decision, the connection was
    /// refused as nobody had decided yet.
    Domain {
        domain: Domain,
        decision: Option<Decision>,
    },
    Prompt {
        by: Prompter,
        at: Timestamp,
        text: String,
    },
    /// The agent's part of a turn begins.
    Answer {
        at: Timestamp,
    },
    /// A paragraph of the agent's text.
    Prose {
        kind: Thinking,
        text: String,
        paragraph: usize,
    },
    Call {
        call: ToolCall,
        outcome: Outcome,
    },
    /// A line the harness wrote on its own, such as on stderr.
    Log(String),
    Plan(Vec<PlanEntry>),
    /// An error reply; when it answers the prompt, it ends the turn, after `elapsed`.
    Error {
        message: String,
        elapsed: Option<SignedDuration>,
    },
    /// The turn ended, after `elapsed`.
    Footer {
        reason: StopReason,
        elapsed: Option<SignedDuration>,
    },
    /// The files a snapshot of the work changed against the session's snapshot before it, at the
    /// end of a block of tool calls, a comment or a turn (SPEC §10). Only the device of the
    /// session has their diff, `snapshot` against `against`.
    Changes {
        snapshot: GitOid,
        against: GitOid,
        files: Vec<ChangedFile>,
    },
    /// A subagent the agent started, in the session `session` (v2), once it is done: what it
    /// did, folded as the agent's own turns are.
    Subagent {
        session: String,
        title: String,
        blocks: Vec<Block>,
        end: SubagentEnd,
    },
    /// The agent compacted its context, or is at it. It stands where the compaction began, and
    /// changes with what the agent reports of it later.
    Compaction(Compaction),
    /// What the agent, not its model, tells the reader, such as that a limit is used up.
    Notice {
        severity: Severity,
        title: String,
        description: Option<String>,
    },
}

enum Turn {
    Closed,
    /// wf prompted the agent with the request `request`, which has not been answered yet.
    Prompted {
        at: Timestamp,
        request: Value,
    },
    /// The agent's part of the turn is open.
    Answering {
        since: Timestamp,
        request: Value,
    },
}

/// A prompt wf sent while a turn ran, which the agent did not answer yet (v2).
struct FurtherPrompt {
    request: Value,
    text: String,
    /// It is among the blocks, as the agent said that it inserted it before it answered.
    shown: bool,
}

/// What a session is doing at the end of its transcript so far.
#[derive(Clone, Debug)]
pub enum Now<'a> {
    /// The most recent call that is still open, the agent's own or else a subagent's.
    Calling(&'a ToolCall),
    /// The last line of what the agent is writing.
    Writing(&'a str),
    /// Waiting for the agent: its turn is open, or a subagent is at work, but nothing is
    /// happening in it.
    Thinking,
    /// The turn is over, and the agent works on in the background (v2): what runs there, by
    /// title.
    Background(&'a [String]),
    /// The turn is over; the agent waits for wf.
    Idle,
}

/// A subagent at work: its own session, announced by a `subagent_update` of its parent's.
pub struct Subagent {
    session: String,
    /// What it was started for, as its `subagent_update` names it.
    pub title: String,
    pub since: Timestamp,
    transcript: Transcript,
}

impl Subagent {
    /// The id of its session.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// What it has done so far.
    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// A message between it and another session (v2), as the agent passes them on: its prompt
    /// from the agent that started it, or its report back.
    fn session_message(&mut self, at: Timestamp, update: &Value) {
        let text = text_of(&update["content"]);
        let transcript = &mut self.transcript;
        transcript.close_prose();
        if update["senderSessionId"] == self.session.as_str() {
            transcript.chunk(at, Thinking::Message, update["messageId"].as_str(), &text);
            transcript.close_prose();
        } else {
            transcript.blocks.push(Block::Prompt {
                by: Prompter::Agent,
                at,
                text,
            });
        }
    }
}

pub struct Transcript {
    blocks: Vec<Block>,
    /// Which of the blocks are compactions, in order.
    compactions: Vec<usize>,
    prose: Option<Prose>,
    paragraphs: usize,
    turn: Turn,
    /// The prompts sent into the open turn, by the id of their request, and the `idle` that came
    /// while one was unanswered, with when it did (v2).
    turn_end: TurnEnd<Value, (Timestamp, Value)>,
    /// Those of them the agent did not answer yet: each is shown where the agent inserted it.
    further: Vec<FurtherPrompt>,
    prompts: usize,
    /// The session goes on in the conversation of another, which had the brief.
    continues: bool,
    /// Open calls, in the order they started.
    calls: Vec<ToolCall>,
    /// Calls of this turn that were denied: what the agent says of them later is left out.
    denied: HashSet<String>,
    /// The ids of the open calls that stand for a permission request naming no call (v2), oldest
    /// first: a decision that names no call is about the first of them.
    requests: VecDeque<String>,
    /// The messages that came in chunks, whose whole text a later upsert repeats (v2).
    chunked: HashSet<String>,
    /// What each terminal of the agent printed, by its id (v2).
    terminals: HashMap<String, String>,
    /// The title of each terminal, call and subagent the agent named, by its kind and id (v2): a
    /// terminal's command, a call's or subagent's title.
    titles: HashMap<(&'static str, String), String>,
    /// What runs in the background, by title, as the latest state of the session listed it (v2).
    background: Vec<String>,
    /// Subagents at work, in the order they started.
    subagents: Vec<Subagent>,
    /// The sessions of the subagents that are done: what still comes from them is left out.
    ended_subagents: HashSet<String>,
    /// The latest `usage_update`.
    usage: Option<UsageUpdate>,
    /// The model the agent runs, by the name it gives it.
    model: Option<String>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self::new()
    }
}

impl Transcript {
    pub fn new() -> Self {
        Self {
            blocks: Vec::new(),
            compactions: Vec::new(),
            prose: None,
            paragraphs: 0,
            turn: Turn::Closed,
            turn_end: TurnEnd::default(),
            further: Vec::new(),
            prompts: 0,
            continues: false,
            calls: Vec::new(),
            denied: HashSet::new(),
            requests: VecDeque::new(),
            chunked: HashSet::new(),
            terminals: HashMap::new(),
            titles: HashMap::new(),
            background: Vec::new(),
            subagents: Vec::new(),
            ended_subagents: HashSet::new(),
            usage: None,
            model: None,
        }
    }

    /// The model the agent runs, by the name it gives it, when it said.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// How full the agent's context window is, and what the connection cost so far, when it
    /// reported it.
    pub fn usage(&self) -> Option<&UsageUpdate> {
        self.usage.as_ref()
    }

    /// The blocks, in order. New ones are only ever appended, and only those of
    /// [`Transcript::compactions`] still change.
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// The compactions among the blocks, in order, each with the index of its block.
    pub fn compactions(&self) -> impl Iterator<Item = (usize, &Compaction)> {
        self.compactions.iter().filter_map(|index| {
            let Block::Compaction(compaction) = &self.blocks[*index] else {
                return None;
            };
            Some((*index, compaction))
        })
    }

    /// The paragraph the agent is writing.
    pub fn open_prose(&self) -> Option<&Prose> {
        self.prose.as_ref()
    }

    /// The calls that have not finished, in the order they started.
    pub fn open_calls(&self) -> &[ToolCall] {
        &self.calls
    }

    /// The subagents still at work, in the order they started.
    pub fn open_subagents(&self) -> &[Subagent] {
        &self.subagents
    }

    /// What the agent runs in the background, by title, as its latest state listed it (v2):
    /// empty when nothing runs there, or the agent does not say.
    pub fn background(&self) -> &[String] {
        &self.background
    }

    pub fn now(&self) -> Now<'_> {
        if matches!(self.turn, Turn::Closed) && !self.background.is_empty() {
            return Now::Background(&self.background);
        }
        if let Some(call) = self.latest_open_call() {
            return Now::Calling(call);
        }
        if let Some(line) = self.prose.as_ref().and_then(|prose| {
            prose
                .text
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
        }) {
            return Now::Writing(line.trim());
        }
        if !self.subagents.is_empty() {
            return Now::Thinking;
        }
        match self.turn {
            Turn::Closed => Now::Idle,
            Turn::Prompted { .. } | Turn::Answering { .. } => Now::Thinking,
        }
    }

    /// The call that started last among the open ones, the agent's own first.
    fn latest_open_call(&self) -> Option<&ToolCall> {
        self.calls.last().or_else(|| {
            self.subagents
                .iter()
                .rev()
                .find_map(|subagent| subagent.transcript.latest_open_call())
        })
    }

    /// Takes in the next entry of the transcript file.
    pub fn push(&mut self, entry: &TranscriptEntry) {
        let message = &entry.message;
        let method = message["method"].as_str();
        match entry.direction {
            Direction::AgentLog => {
                let text = message.as_str().unwrap_or("");
                self.blocks.push(Block::Log(text.to_owned()));
            }
            Direction::ToAgent => {
                if method == Some("session/prompt") {
                    self.prompt(entry.at, message);
                } else if method == Some("initialize") {
                    // A new agent process: a turn the last one left open will not end.
                    self.turn = Turn::Closed;
                    self.turn_end = TurnEnd::default();
                    self.further.clear();
                }
            }
            Direction::Wf => {
                if let Ok(domain) = serde_json::from_value(message["domain"].clone()) {
                    let decision = serde_json::from_value(message["decision"].clone()).ok();
                    self.blocks.push(Block::Domain { domain, decision });
                } else if let Ok(decision) = serde_json::from_value(message["decision"].clone()) {
                    self.decided(entry.at, message["toolCallId"].as_str(), &decision);
                } else if let Some(snapshot) = message["snapshot"].as_str() {
                    self.snapshot(snapshot, &message["changes"]);
                } else if let Ok(session) = serde_json::from_value(message["continues"].clone()) {
                    self.continues = true;
                    self.blocks.push(Block::Continues { session });
                }
            }
            Direction::FromAgent => match method {
                Some("session/update") => {
                    let params = &message["params"];
                    let session = params["sessionId"].as_str().unwrap_or("");
                    self.session_update(entry.at, session, &params["update"]);
                }
                Some("session/request_permission") => {
                    let session = message["params"]["sessionId"].as_str().unwrap_or("");
                    self.of_session(session).permission(entry.at, message);
                }
                Some(_) => {}
                None => {
                    // The result of session/new, session/load or session/set_config_option.
                    if let Some(options) = message["result"].get("configOptions") {
                        self.model = model(options);
                    }
                    // In v1 the answer to the prompt ends the turn; in v2 it only says the
                    // prompt was taken in, with the id of its message.
                    if let Some(reason) = message["result"]["stopReason"].as_str() {
                        let elapsed = self.close_turn(entry.at);
                        self.blocks.push(Block::Footer {
                            reason: StopReason::parse(reason),
                            elapsed,
                        });
                    } else if self.further_answered(entry.at, message) {
                        // Shown, or not taken in and told again later.
                    } else if let Some(error) = message["error"]["message"].as_str() {
                        self.error(entry.at, &message["id"], error);
                    }
                }
            },
        }
    }

    /// The session ended: what is still open will not finish.
    pub fn end(&mut self) {
        self.unfinished_calls();
        for index in &self.compactions {
            if let Block::Compaction(compaction) = &mut self.blocks[*index] {
                compaction.end();
            }
        }
        for subagent in std::mem::take(&mut self.subagents) {
            self.answering(subagent.since);
            self.close_subagent(subagent, SubagentEnd::Unfinished);
        }
    }

    /// Whether the session `session` is one of the subagents, at work or done, or one of theirs.
    fn knows(&self, session: &str) -> bool {
        self.ended_subagents.contains(session)
            || self
                .subagents
                .iter()
                .any(|subagent| subagent.session == session || subagent.transcript.knows(session))
    }

    /// The transcript of the subagent at work in the session `session`, or of this one when no
    /// subagent is.
    fn of_session(&mut self, session: &str) -> &mut Transcript {
        let Some(index) = self
            .subagents
            .iter()
            .position(|subagent| subagent.session == session || subagent.transcript.knows(session))
        else {
            return self;
        };
        let subagent = &mut self.subagents[index];
        if subagent.session == session {
            &mut subagent.transcript
        } else {
            subagent.transcript.of_session(session)
        }
    }

    /// An update of the session `session`: of this one, or of a subagent's, which its `idle`
    /// state ends.
    fn session_update(&mut self, at: Timestamp, session: &str, update: &Value) {
        if self.ended_subagents.contains(session) {
            return;
        }
        let Some(index) = self
            .subagents
            .iter()
            .position(|subagent| subagent.session == session || subagent.transcript.knows(session))
        else {
            self.update(at, update);
            return;
        };
        let subagent = &mut self.subagents[index];
        if subagent.session != session {
            subagent.transcript.session_update(at, session, update);
            return;
        }
        match update["sessionUpdate"].as_str() {
            Some("state_update") if update["state"] == "idle" => {
                self.end_subagent(index, at, update)
            }
            Some("session_message") => subagent.session_message(at, update),
            _ => subagent.transcript.update(at, update),
        }
    }

    /// The subagent at `index` went idle, in the state `state`.
    fn end_subagent(&mut self, index: usize, at: Timestamp, state: &Value) {
        let subagent = self.subagents.remove(index);
        let elapsed = at.duration_since(subagent.since);
        let end = match state["stopReason"].as_str() {
            Some("error") => SubagentEnd::Failed {
                message: state["error"]["message"]
                    .as_str()
                    .unwrap_or("failed")
                    .to_owned(),
                elapsed,
            },
            reason => SubagentEnd::Stopped {
                reason: StopReason::parse(reason.unwrap_or("end_turn")),
                elapsed,
            },
        };
        self.close_prose();
        self.answering(at);
        self.close_subagent(subagent, end);
    }

    /// Ends what the subagent left open and makes it a block.
    fn close_subagent(&mut self, mut subagent: Subagent, end: SubagentEnd) {
        subagent.transcript.end();
        self.ended_subagents
            .extend(subagent.transcript.ended_subagents.drain());
        self.ended_subagents.insert(subagent.session.clone());
        self.blocks.push(Block::Subagent {
            session: subagent.session,
            title: subagent.title,
            blocks: subagent.transcript.blocks,
            end,
        });
    }

    /// A `subagent_update` (v2): it announces a subagent, names it, or says it is done.
    fn subagent(&mut self, at: Timestamp, update: &Value) {
        let Some(session) = update["sessionId"].as_str() else {
            return;
        };
        if self.ended_subagents.contains(session) {
            return;
        }
        let title = update["title"]
            .as_str()
            .or_else(|| update["description"].as_str());
        let index = match self
            .subagents
            .iter()
            .position(|subagent| subagent.session == session)
        {
            Some(index) => index,
            None => {
                self.subagents.push(Subagent {
                    session: session.to_owned(),
                    title: String::new(),
                    since: at,
                    transcript: Transcript::new(),
                });
                self.subagents.len() - 1
            }
        };
        if let Some(title) = title {
            title.clone_into(&mut self.subagents[index].title);
        }
        if update["state"]["state"] == "idle" {
            self.end_subagent(index, at, &update["state"]);
        }
    }

    /// Ends the paragraph being written.
    fn close_prose(&mut self) {
        let Some(prose) = self.prose.take() else {
            return;
        };
        if prose.text.trim().is_empty() {
            return;
        }
        self.blocks.push(Block::Prose {
            kind: prose.kind,
            text: prose.text,
            paragraph: prose.paragraph,
        });
    }

    fn open_prose_with(&mut self, kind: Thinking, message: Option<String>, at: Timestamp) {
        self.paragraphs += 1;
        self.prose = Some(Prose {
            kind,
            message,
            text: String::new(),
            at,
            paragraph: self.paragraphs,
        });
    }

    /// Opens the agent's part of the turn, unless it is open already.
    fn answering(&mut self, at: Timestamp) {
        let (since, request) = match std::mem::replace(&mut self.turn, Turn::Closed) {
            turn @ Turn::Answering { .. } => {
                self.turn = turn;
                return;
            }
            Turn::Prompted { at, request } => (at, request),
            Turn::Closed => (at, Value::Null),
        };
        self.turn = Turn::Answering { since, request };
        self.blocks.push(Block::Answer { at });
    }

    /// A chunk of the agent's text. A chunk of another message, or of thoughts after a message,
    /// starts a paragraph of its own.
    fn chunk(&mut self, at: Timestamp, kind: Thinking, message: Option<&str>, text: &str) {
        if self
            .prose
            .as_ref()
            .is_some_and(|prose| prose.kind != kind || prose.message.as_deref() != message)
        {
            self.close_prose();
        }
        if let Some(message) = message
            && !self.chunked.contains(message)
        {
            self.chunked.insert(message.to_owned());
        }
        self.answering(at);
        if self.prose.is_none() {
            self.open_prose_with(kind, message.map(str::to_owned), at);
        }
        let prose = self.prose.as_mut().expect("it was just opened");
        prose.text.push_str(text);
        prose.at = at;
        while let Some(boundary) = self
            .prose
            .as_ref()
            .and_then(|prose| layout::paragraph_boundary(&prose.text))
        {
            let prose = self.prose.as_mut().expect("a boundary was found in it");
            let tail = prose.text.split_off(boundary);
            let message = prose.message.clone();
            self.close_prose();
            self.open_prose_with(kind, message, at);
            self.prose.as_mut().expect("it was just opened").text = tail;
        }
    }

    /// A message or thought as a whole (v2): its text, unless it came in chunks already.
    fn whole_message(&mut self, at: Timestamp, kind: Thinking, update: &Value) {
        let Some(message) = update["messageId"].as_str() else {
            return;
        };
        if self.chunked.contains(message) {
            return;
        }
        let text = text_of(&update["content"]);
        if !text.is_empty() {
            self.chunk(at, kind, Some(message), &text);
        }
    }

    /// A snapshot of the work, with what it changed. It comes once the agent writes again after
    /// its calls, so it goes before the paragraph being written, which is not a block yet, and
    /// leaves it open; one that changed nothing shows nothing.
    fn snapshot(&mut self, snapshot: &str, changes: &Value) {
        let (Ok(snapshot), Ok(changes)) = (snapshot.parse(), SnapshotChanges::deserialize(changes))
        else {
            return;
        };
        if changes.files.is_empty() {
            return;
        }
        self.blocks.push(Block::Changes {
            snapshot,
            against: changes.against,
            files: changes.files,
        });
    }

    /// wf decided a permission request, right before answering it: the one for the call
    /// `call_id`, or the oldest open one that names no call. A call that was denied is done
    /// with, and so is a request without a call that was allowed. Returns whether this
    /// transcript or one of its subagents had the request.
    fn decided(&mut self, at: Timestamp, call_id: Option<&str>, decision: &Decision) -> bool {
        let index = match call_id {
            Some(id) => self.calls.iter().position(|call| call.id == id),
            None => self
                .requests
                .pop_front()
                .and_then(|id| self.calls.iter().position(|call| call.id == id)),
        };
        let Some(index) = index else {
            return self
                .subagents
                .iter_mut()
                .any(|subagent| subagent.transcript.decided(at, call_id, decision));
        };
        let call = &mut self.calls[index];
        call.since = at;
        call.asked = Asked::Answered(decision.clone());
        let outcome = match (decision.permission, call_id) {
            (Permission::Allow, Some(_)) => return true,
            (Permission::Allow, None) => Outcome::Allowed,
            (Permission::Deny, _) => Outcome::Denied,
        };
        let call = self.calls.remove(index);
        self.denied.insert(call.id.clone());
        self.close_prose();
        self.answering(at);
        self.push_call(call, outcome);
        true
    }

    /// A permission request: about a tool call in v1; in v2 with a title, about a subject that may
    /// name a call. One that names none stands for a call of its own.
    fn permission(&mut self, at: Timestamp, message: &Value) {
        let params = &message["params"];
        let (mut fields, title) = if params["toolCall"].is_object() {
            (params["toolCall"].clone(), None)
        } else {
            let subject = &params["subject"];
            let fields = match subject["type"].as_str() {
                Some("tool_call") => subject["toolCall"].clone(),
                Some("command") => {
                    json!({"toolCallId": subject["toolCallId"], "kind": "execute"})
                }
                _ => json!({}),
            };
            (fields, params["title"].as_str())
        };
        let named = fields["toolCallId"].is_string();
        if !named {
            let id = format!("permission {}", message["id"]);
            fields["toolCallId"] = json!(id);
            self.requests.push_back(id);
        }
        let call = self.call(at, &fields);
        if call.title.is_empty()
            && let Some(title) = title
        {
            title.clone_into(&mut call.title);
        }
        if !named && call.name.is_empty() {
            "Permission".clone_into(&mut call.name);
        }
        call.asked = Asked::Waiting;
        let id = call.id.clone();
        self.denied.remove(&id);
    }

    /// The agent inserted `text`, a prompt sent into the open turn.
    fn further_inserted(&mut self, at: Timestamp, text: String) {
        self.close_prose();
        self.blocks.push(Block::Prompt {
            by: Prompter::WfDuringTurn,
            at,
            text,
        });
        match std::mem::replace(&mut self.turn, Turn::Closed) {
            Turn::Answering { since, request } => {
                self.turn = Turn::Prompted { at: since, request };
            }
            turn @ (Turn::Prompted { .. } | Turn::Closed) => self.turn = turn,
        }
    }

    /// The answer to a prompt sent into the open turn; whether `message` is one. One the agent
    /// inserted is shown here, and the agent's part of the turn goes on after it.
    fn further_answered(&mut self, at: Timestamp, message: &Value) -> bool {
        let Some(index) = self
            .further
            .iter()
            .position(|further| further.request == message["id"])
        else {
            return false;
        };
        let FurtherPrompt {
            request,
            text,
            shown,
        } = self.further.remove(index);
        let inserted = message["result"]["messageId"].as_str();
        if inserted.is_some() && !shown {
            self.further_inserted(at, text);
        }
        let answer = inserted.map_or(Answer::NotInserted, Answer::Inserted);
        if let Some((idle_at, state)) = self.turn_end.answered(&request, answer) {
            self.idle(idle_at, &state);
        }
        true
    }

    fn prompt(&mut self, at: Timestamp, message: &Value) {
        let text = text_of(&message["params"]["prompt"]);
        if !matches!(self.turn, Turn::Closed) {
            let request = message["id"].clone();
            self.turn_end.prompted(request.clone());
            self.further.push(FurtherPrompt {
                request,
                text,
                shown: false,
            });
            return;
        }
        let by = if self.prompts == 0 && !self.continues {
            Prompter::Brief
        } else {
            Prompter::Wf
        };
        self.prompts += 1;
        self.close_prose();
        self.turn = Turn::Prompted {
            at,
            request: message["id"].clone(),
        };
        self.blocks.push(Block::Prompt { by, at, text });
    }

    /// The calls left open, which end with the turn or the session.
    fn unfinished_calls(&mut self) {
        self.close_prose();
        self.denied.clear();
        self.requests.clear();
        for call in std::mem::take(&mut self.calls) {
            self.answering(call.since);
            self.push_call(call, Outcome::Unfinished);
        }
    }

    /// A call that is done, with what its terminals printed in place of them.
    fn push_call(&mut self, mut call: ToolCall, outcome: Outcome) {
        for part in &mut call.content {
            if let CallContent::Terminal(id) = part {
                let output = self.terminals.get(id).cloned().unwrap_or_default();
                *part = CallContent::Text(output);
            }
        }
        self.blocks.push(Block::Call { call, outcome });
    }

    /// Closes the turn: the calls it left open, then how long it took.
    fn close_turn(&mut self, at: Timestamp) -> Option<SignedDuration> {
        self.unfinished_calls();
        match std::mem::replace(&mut self.turn, Turn::Closed) {
            Turn::Prompted { at: since, .. } | Turn::Answering { since, .. } => {
                Some(at.duration_since(since))
            }
            Turn::Closed => None,
        }
    }

    /// An error reply: to the prompt of the turn, it ends the turn; to anything else, it is shown
    /// where it comes.
    fn error(&mut self, at: Timestamp, request: &Value, error: &str) {
        let ends_turn = match &self.turn {
            Turn::Prompted {
                request: prompt, ..
            }
            | Turn::Answering {
                request: prompt, ..
            } => prompt == request,
            Turn::Closed => false,
        };
        let elapsed = if ends_turn {
            self.close_turn(at)
        } else {
            self.close_prose();
            self.answering(at);
            None
        };
        self.blocks.push(Block::Error {
            message: error.to_owned(),
            elapsed,
        });
    }

    /// The agent went idle (v2), which ends the turn when one is open: with its stop reason, or
    /// with the error that stopped it.
    fn idle(&mut self, at: Timestamp, state: &Value) {
        if matches!(self.turn, Turn::Closed) {
            return;
        }
        let elapsed = self.close_turn(at);
        self.turn_end = TurnEnd::default();
        let block = match state["stopReason"].as_str() {
            Some("error") => Block::Error {
                message: state["error"]["message"]
                    .as_str()
                    .unwrap_or("failed")
                    .to_owned(),
                elapsed,
            },
            reason => Block::Footer {
                reason: StopReason::parse(reason.unwrap_or("end_turn")),
                elapsed,
            },
        };
        self.blocks.push(block);
    }

    fn update(&mut self, at: Timestamp, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                let text = update["content"]["text"].as_str().unwrap_or("");
                self.chunk(at, Thinking::Message, update["messageId"].as_str(), text);
            }
            Some("agent_thought_chunk") => {
                let text = update["content"]["text"].as_str().unwrap_or("");
                self.chunk(at, Thinking::Thought, update["messageId"].as_str(), text);
            }
            Some("agent_message") => self.whole_message(at, Thinking::Message, update),
            Some("agent_thought") => self.whole_message(at, Thinking::Thought, update),
            Some("tool_call" | "tool_call_update") => {
                self.name("tool_call", update["toolCallId"].as_str(), &update["title"]);
                self.tool(at, update);
            }
            Some("tool_call_content_chunk") => self.tool_content_chunk(at, update),
            Some("terminal_update") => {
                self.name(
                    "terminal",
                    update["terminalId"].as_str(),
                    &update["command"],
                );
                if let (Some(id), Some(data)) = (
                    update["terminalId"].as_str(),
                    update["output"]["data"].as_str(),
                ) {
                    self.terminals
                        .insert(id.to_owned(), content::terminal_text(data));
                }
            }
            Some("terminal_output_chunk") => {
                if let (Some(id), Some(data)) =
                    (update["terminalId"].as_str(), update["data"].as_str())
                {
                    self.terminals
                        .entry(id.to_owned())
                        .or_default()
                        .push_str(&content::terminal_text(data));
                }
            }
            Some("state_update") => {
                self.listed(update.get("background"));
                if update["state"] == "idle"
                    && let Some((at, state)) = self.turn_end.idle((at, update.clone()))
                {
                    self.idle(at, &state);
                }
            }
            Some("user_message" | "user_message_chunk") => {
                // Prompts are inserted in the order they were sent, so it is the first one left:
                // the answer that names the message may come only later.
                if let Some(message) = update["messageId"].as_str()
                    && self.turn_end.inserted(message)
                    && let Some(further) = self.further.iter_mut().find(|further| !further.shown)
                {
                    further.shown = true;
                    let text = further.text.clone();
                    self.further_inserted(at, text);
                }
            }
            Some("subagent_update") => {
                self.name("subagent", update["sessionId"].as_str(), &update["title"]);
                self.subagent(at, update);
            }
            Some("plan") => self.plan(at, &update["entries"]),
            Some("plan_update") if update["plan"]["type"] == "items" => {
                self.plan(at, &update["plan"]["entries"]);
            }
            Some("compaction_update") => {
                if let Some(compaction) = self.compaction(update) {
                    compaction.update(update);
                }
            }
            Some("compaction_summary_chunk") => {
                if let Some(compaction) = self.compaction(update) {
                    compaction.append(&update["content"]);
                }
            }
            Some("notice") => self.notice(update),
            Some("usage_update") => {
                if let Some(usage) = UsageUpdate::parse(update) {
                    self.usage = Some(usage);
                }
            }
            Some("config_option_update") => self.model = model(&update["configOptions"]),
            _ => {}
        }
    }

    /// The compaction `update` is about. The first update of one makes its block, and it stays
    /// there; it neither opens nor ends the agent's part of the turn.
    fn compaction(&mut self, update: &Value) -> Option<&mut Compaction> {
        let id = update["compactionId"].as_str()?;
        let known = self
            .compactions()
            .find(|(_, compaction)| compaction.id == id)
            .map(|(index, _)| index);
        let index = known.unwrap_or_else(|| {
            self.close_prose();
            self.blocks.push(Block::Compaction(Compaction::new(id)));
            self.compactions.push(self.blocks.len() - 1);
            self.blocks.len() - 1
        });
        let Block::Compaction(compaction) = &mut self.blocks[index] else {
            return None;
        };
        Some(compaction)
    }

    /// A notice: it goes after what the agent wrote before it, and leaves the turn as it is.
    fn notice(&mut self, update: &Value) {
        self.close_prose();
        self.blocks.push(Block::Notice {
            severity: Severity::parse(update["severity"].as_str().unwrap_or("notice")),
            title: update["title"].as_str().unwrap_or_default().to_owned(),
            description: update["description"].as_str().map(str::to_owned),
        });
    }

    /// Takes in the title an upsert gives the terminal, call or subagent `id` of `kind`: one
    /// left out stays as it is, and `null` clears it (v2).
    fn name(&mut self, kind: &'static str, id: Option<&str>, title: &Value) {
        let Some(id) = id else {
            return;
        };
        match title {
            Value::String(title) => {
                self.titles.insert((kind, id.to_owned()), title.clone());
            }
            Value::Null => {
                self.titles.remove(&(kind, id.to_owned()));
            }
            Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {}
        }
    }

    /// The `background` list of a state (v2), each by its title or else by what it is. A state
    /// without one does not say what runs.
    fn listed(&mut self, background: Option<&Value>) {
        let listed = background.and_then(Value::as_array).into_iter().flatten();
        self.background = listed
            .map(|work| {
                let (kind, id, untitled) = match work["type"].as_str() {
                    Some("terminal") => ("terminal", &work["terminalId"], "a terminal"),
                    Some("tool_call") => ("tool_call", &work["toolCallId"], "a call"),
                    Some("subagent") => ("subagent", &work["sessionId"], "a subagent"),
                    _ => ("", &Value::Null, "other work"),
                };
                id.as_str()
                    .and_then(|id| self.titles.get(&(kind, id.to_owned())))
                    .cloned()
                    .unwrap_or_else(|| untitled.to_owned())
            })
            .collect();
    }

    fn plan(&mut self, at: Timestamp, entries: &Value) {
        self.close_prose();
        self.answering(at);
        let entries = entries
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| PlanEntry {
                status: match entry["status"].as_str() {
                    Some("completed") => PlanStatus::Completed,
                    Some("in_progress") => PlanStatus::InProgress,
                    _ => PlanStatus::Pending,
                },
                content: entry["content"].as_str().unwrap_or("?").to_owned(),
            })
            .collect();
        self.blocks.push(Block::Plan(entries));
    }

    /// The open call `fields` is about, taking in what they say of it: a field left out stays as
    /// it is, and `null` clears it (v2).
    fn call(&mut self, at: Timestamp, fields: &Value) -> &mut ToolCall {
        let id = fields["toolCallId"].as_str().unwrap_or("?");
        let index = match self.calls.iter().position(|call| call.id == id) {
            Some(index) => index,
            None => {
                self.calls.push(ToolCall {
                    id: id.to_owned(),
                    name: String::new(),
                    title: String::new(),
                    since: at,
                    content: Vec::new(),
                    asked: Asked::Not,
                });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[index];
        match fields.get("name") {
            Some(Value::String(name)) => name.clone_into(&mut call.name),
            Some(Value::Null) => call.name.clear(),
            _ => {}
        }
        if call.name.is_empty()
            && let Some(kind) = fields["kind"].as_str()
        {
            layout::kind_name(kind).clone_into(&mut call.name);
        }
        match fields.get("title") {
            Some(Value::String(title)) => title.clone_into(&mut call.title),
            Some(Value::Null) => call.title.clear(),
            _ => {}
        }
        // An empty list leaves the content as it is: agents send one with an update that is
        // about something else.
        match fields.get("content") {
            Some(Value::Array(content)) if !content.is_empty() => {
                call.content = content::parse(content);
            }
            Some(Value::Null) => call.content.clear(),
            _ => {}
        }
        call
    }

    fn tool(&mut self, at: Timestamp, update: &Value) {
        if update["toolCallId"]
            .as_str()
            .is_some_and(|id| self.denied.contains(id))
        {
            return;
        }
        self.close_prose();
        self.answering(at);
        let outcome = match update["status"].as_str() {
            Some("completed") => Some(Outcome::Completed(at)),
            Some("failed") => Some(Outcome::Failed(at)),
            Some("cancelled") => Some(Outcome::Unfinished),
            _ => None,
        };
        let id = self.call(at, update).id.clone();
        let Some(outcome) = outcome else {
            return;
        };
        let index = self
            .calls
            .iter()
            .position(|call| call.id == id)
            .expect("the call was just taken in");
        let call = self.calls.remove(index);
        self.push_call(call, outcome);
    }

    /// A part of a call's content streamed on its own (v2): text joins the text before it.
    fn tool_content_chunk(&mut self, at: Timestamp, update: &Value) {
        let Some(id) = update["toolCallId"].as_str() else {
            return;
        };
        if self.denied.contains(id) {
            return;
        }
        self.close_prose();
        self.answering(at);
        let call = self.call(at, &json!({"toolCallId": id}));
        for part in content::parse_one(&update["content"]) {
            match (call.content.last_mut(), part) {
                (Some(CallContent::Text(text)), CallContent::Text(more)) => text.push_str(&more),
                (_, part) => call.content.push(part),
            }
        }
    }
}

/// The text of a list of content blocks, one block to a line.
fn text_of(blocks: &Value) -> String {
    blocks
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The model among the session config options `options`: the name of its current value, or the
/// value itself when the agent gives it no name.
fn model(options: &Value) -> Option<String> {
    let model = options
        .as_array()?
        .iter()
        .find(|option| option["category"] == "model")?;
    let current = model["currentValue"].as_str()?;
    // The values may come in groups, each with values of its own.
    let values = model["options"].as_array().into_iter().flatten();
    let name = values
        .flat_map(|value| match value["options"].as_array() {
            Some(group) => group.iter().collect(),
            None => vec![value],
        })
        .find(|value| value["value"] == current)
        .and_then(|value| value["name"].as_str());
    Some(name.unwrap_or(current).to_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wf_core::id::HashId;

    use super::*;

    fn entry(seconds: i64, direction: Direction, message: Value) -> TranscriptEntry {
        TranscriptEntry {
            at: Timestamp::from_second(seconds).unwrap(),
            direction,
            message,
        }
    }

    fn update(seconds: i64, update: Value) -> TranscriptEntry {
        entry(
            seconds,
            Direction::FromAgent,
            json!({"method": "session/update", "params": {"update": update}}),
        )
    }

    #[test]
    fn now_is_the_latest_open_call_then_the_text_being_written() {
        let mut transcript = Transcript::new();
        assert!(matches!(transcript.now(), Now::Idle));
        transcript.push(&entry(
            0,
            Direction::ToAgent,
            json!({"id": 1, "method": "session/prompt", "params": {"prompt": [{"type": "text", "text": "Do it"}]}}),
        ));
        assert!(matches!(transcript.now(), Now::Thinking));
        transcript.push(&update(
            1,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Reading.\n\nNow the tests"}}),
        ));
        assert!(matches!(transcript.now(), Now::Writing("Now the tests")));
        transcript.push(&update(
            2,
            json!({"sessionUpdate": "tool_call", "toolCallId": "1", "name": "Bash", "title": "cargo test"}),
        ));
        assert!(matches!(transcript.now(), Now::Calling(call) if call.title == "cargo test"));
        transcript.push(&update(
            3,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "1", "status": "completed"}),
        ));
        assert!(matches!(transcript.now(), Now::Thinking));
        transcript.push(&entry(
            4,
            Direction::FromAgent,
            json!({"id": 1, "result": {"stopReason": "end_turn"}}),
        ));
        assert!(matches!(transcript.now(), Now::Idle));
    }

    #[test]
    fn background_work_is_named_by_its_upserts_and_is_what_happens_after_the_turn() {
        let idle = |seconds, background: Value| {
            update(
                seconds,
                json!({"sessionUpdate": "state_update", "state": "idle", "background": background}),
            )
        };
        let mut transcript = fold(&[
            prompt(0, "1", "Test it"),
            update(
                1,
                json!({"sessionUpdate": "terminal_update", "terminalId": "t1", "command": "cargo test"}),
            ),
            update(
                1,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "Watch src"}),
            ),
            update(
                2,
                json!({"sessionUpdate": "state_update", "state": "running", "background": [{"type": "terminal", "terminalId": "t1"}]}),
            ),
        ]);
        assert_eq!(transcript.background(), ["cargo test"]);
        // While the turn runs, what it does shows.
        assert!(matches!(transcript.now(), Now::Calling(call) if call.title == "Watch src"));
        transcript.push(&idle(
            3,
            json!([
                {"type": "terminal", "terminalId": "t1"},
                {"type": "tool_call", "toolCallId": "c1"},
                {"type": "terminal", "terminalId": "t9"},
            ]),
        ));
        let Now::Background(titles) = transcript.now() else {
            panic!("work in the background");
        };
        assert_eq!(titles, ["cargo test", "Watch src", "a terminal"]);
        assert_eq!(
            background_line(titles),
            "3 in the background: cargo test, Watch src, a terminal"
        );
        transcript.push(&idle(4, json!([])));
        assert!(matches!(transcript.now(), Now::Idle));
        transcript.push(&idle(5, json!([{"type": "terminal", "terminalId": "t1"}])));
        // A state that leaves the list out does not say what runs.
        transcript.push(&update(
            6,
            json!({"sessionUpdate": "state_update", "state": "idle"}),
        ));
        assert!(transcript.background().is_empty());
    }

    #[test]
    fn usage_is_the_latest_update() {
        let mut transcript = Transcript::new();
        transcript.push(&update(
            0,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi"}}),
        ));
        assert_eq!(transcript.usage(), None);
        transcript.push(&update(
            1,
            json!({"sessionUpdate": "usage_update", "used": 1000, "size": 200000}),
        ));
        transcript.push(&update(
            2,
            json!({"sessionUpdate": "usage_update", "used": 68620, "size": 1000000, "cost": {"amount": 0.0014, "currency": "USD"}}),
        ));
        assert_eq!(
            transcript.usage(),
            Some(&UsageUpdate {
                used: 68620,
                size: 1000000,
                cost: Some(wf_harness::usage::Cost {
                    amount: 0.0014,
                    currency: "USD".to_owned(),
                }),
            })
        );
    }

    fn options(current: &str) -> Value {
        json!([
            {"id": "mode", "category": "mode", "currentValue": "default", "type": "select", "options": [{"value": "default", "name": "Manual"}]},
            {"id": "model", "category": "model", "currentValue": current, "type": "select", "options": [
                {"value": "opus", "name": "Opus 5.5"},
                {"value": "sonnet", "name": "Sonnet 5.5"},
                {"value": "custom"},
            ]},
        ])
    }

    #[test]
    fn model_is_the_name_of_the_current_option() {
        let mut transcript = Transcript::new();
        transcript.push(&entry(
            0,
            Direction::FromAgent,
            json!({"id": "1", "result": {"sessionId": "s", "configOptions": options("opus")}}),
        ));
        assert_eq!(transcript.model(), Some("Opus 5.5"));
        transcript.push(&update(
            1,
            json!({"sessionUpdate": "config_option_update", "configOptions": options("sonnet")}),
        ));
        assert_eq!(transcript.model(), Some("Sonnet 5.5"));
        transcript.push(&entry(
            2,
            Direction::FromAgent,
            json!({"id": "2", "result": {"configOptions": options("custom")}}),
        ));
        assert_eq!(transcript.model(), Some("custom"));
    }

    #[test]
    fn model_is_none_without_config_options() {
        let mut transcript = Transcript::new();
        transcript.push(&entry(
            0,
            Direction::FromAgent,
            json!({"id": "1", "result": {"sessionId": "s"}}),
        ));
        assert_eq!(transcript.model(), None);
    }

    /// What the blocks say, in a line each, without their times.
    fn outline(blocks: &[Block]) -> Vec<String> {
        blocks
            .iter()
            .map(|block| match block {
                Block::Continues { session } => format!("continues {}", session.short()),
                Block::Domain { domain, .. } => format!("domain {domain}"),
                Block::Prompt { by, text, .. } => format!("{by:?}: {text}"),
                Block::Answer { .. } => "answer".to_owned(),
                Block::Prose { kind, text, .. } => format!("{kind:?}: {}", text.trim()),
                Block::Call { call, outcome } => {
                    let outcome = match outcome {
                        Outcome::Completed(_) => "completed",
                        Outcome::Failed(_) => "failed",
                        Outcome::Denied => "denied",
                        Outcome::Allowed => "allowed",
                        Outcome::Unfinished => "unfinished",
                    };
                    let content: Vec<String> = call
                        .content
                        .iter()
                        .map(|part| match part {
                            CallContent::Text(text) => text.clone(),
                            CallContent::Edit(edit) => edit.label(),
                            CallContent::Terminal(id) => format!("terminal {id}"),
                        })
                        .collect();
                    format!("{} {}: {outcome} {content:?}", call.name, call.title)
                }
                Block::Log(text) => format!("log {text}"),
                Block::Plan(entries) => format!("plan of {}", entries.len()),
                Block::Error { message, .. } => format!("error {message}"),
                Block::Footer { reason, .. } => format!("footer {reason:?}"),
                Block::Changes { files, .. } => format!("changes of {}", files.len()),
                Block::Subagent {
                    title, blocks, end, ..
                } => {
                    let end = match end {
                        SubagentEnd::Stopped { reason, .. } => format!("{reason:?}"),
                        SubagentEnd::Failed { message, .. } => format!("failed {message}"),
                        SubagentEnd::Unfinished => "unfinished".to_owned(),
                    };
                    format!("subagent {title} {end} {:?}", outline(blocks))
                }
                Block::Compaction(Compaction {
                    status,
                    summary,
                    error,
                    ..
                }) => format!("compaction {status:?} {summary:?} {error:?}"),
                Block::Notice {
                    severity,
                    title,
                    description,
                } => format!("notice {severity:?} {title} {description:?}"),
            })
            .collect()
    }

    fn fold(entries: &[TranscriptEntry]) -> Transcript {
        let mut transcript = Transcript::new();
        for entry in entries {
            transcript.push(entry);
        }
        transcript
    }

    #[test]
    fn a_session_that_continues_another_says_so_and_has_no_brief() {
        let previous = SessionId::from_bytes([7; 32]);
        let transcript = fold(&[
            TranscriptEntry::continues(Timestamp::UNIX_EPOCH, previous),
            prompt(1, "1", "It came back"),
        ]);
        assert_eq!(
            outline(transcript.blocks()),
            [
                format!("continues {}", previous.short()),
                "Wf: It came back".to_owned()
            ]
        );
    }

    fn prompt(seconds: i64, id: &str, text: &str) -> TranscriptEntry {
        entry(
            seconds,
            Direction::ToAgent,
            json!({"id": id, "method": "session/prompt", "params": {"prompt": [{"type": "text", "text": text}]}}),
        )
    }

    fn result(seconds: i64, id: &str, result: Value) -> TranscriptEntry {
        entry(
            seconds,
            Direction::FromAgent,
            json!({"id": id, "result": result}),
        )
    }

    fn in_session(seconds: i64, session: &str, update: Value) -> TranscriptEntry {
        entry(
            seconds,
            Direction::FromAgent,
            json!({"method": "session/update", "params": {"sessionId": session, "update": update}}),
        )
    }

    fn decision(seconds: i64, call: Option<&str>, permission: &str) -> TranscriptEntry {
        entry(
            seconds,
            Direction::Wf,
            json!({"toolCallId": call, "decision": {"permission": permission, "by": {"kind": "rules"}}}),
        )
    }

    #[test]
    fn a_v2_turn_reads_as_the_v1_turn_it_stands_for() {
        let v1 = fold(&[
            prompt(0, "1", "Do it"),
            update(
                1,
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "Reading "}}),
            ),
            update(
                1,
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "first."}}),
            ),
            update(
                2,
                json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "name": "Bash", "title": "Terminal", "kind": "execute", "content": []}),
            ),
            update(
                3,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "cargo test"}),
            ),
            update(
                4,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "ok"}}]}),
            ),
            update(
                5,
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m2", "content": {"type": "text", "text": "Done."}}),
            ),
            result(6, "1", json!({"stopReason": "end_turn"})),
        ]);
        let v2 = fold(&[
            prompt(0, "1", "Do it"),
            result(0, "1", json!({"messageId": "u1"})),
            update(
                0,
                json!({"sessionUpdate": "state_update", "state": "running"}),
            ),
            update(
                1,
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "Reading "}}),
            ),
            update(
                1,
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "first."}}),
            ),
            // A message as a whole, after its chunks, repeats them.
            update(
                1,
                json!({"sessionUpdate": "agent_message", "messageId": "m1", "content": [{"type": "text", "text": "Reading first."}]}),
            ),
            update(
                2,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "Bash", "title": "Terminal", "kind": "execute", "status": "pending", "content": [{"type": "terminal", "terminalId": "t1"}]}),
            ),
            update(
                3,
                json!({"sessionUpdate": "terminal_update", "terminalId": "t1", "command": "cargo test"}),
            ),
            update(
                3,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "cargo test"}),
            ),
            update(
                4,
                json!({"sessionUpdate": "terminal_update", "terminalId": "t1", "output": {"data": "b2s="}, "exitStatus": {"exitCode": 0}}),
            ),
            update(
                4,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"}),
            ),
            update(
                5,
                json!({"sessionUpdate": "agent_message", "messageId": "m2", "content": [{"type": "text", "text": "Done."}]}),
            ),
            update(
                6,
                json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
            ),
        ]);
        assert_eq!(
            outline(v2.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Message: Reading first.",
                "Bash cargo test: completed [\"ok\"]",
                "Message: Done.",
                "footer EndTurn",
            ]
        );
        assert_eq!(outline(v1.blocks()), outline(v2.blocks()));
    }

    fn user_message(seconds: i64, id: &str) -> TranscriptEntry {
        update(
            seconds,
            json!({"sessionUpdate": "user_message", "messageId": id, "content": []}),
        )
    }

    fn idle(seconds: i64) -> TranscriptEntry {
        update(
            seconds,
            json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
        )
    }

    fn says(seconds: i64, id: &str, text: &str) -> TranscriptEntry {
        update(
            seconds,
            json!({"sessionUpdate": "agent_message_chunk", "messageId": id, "content": {"type": "text", "text": text}}),
        )
    }

    fn turn_length(transcript: &Transcript) -> Vec<Option<SignedDuration>> {
        transcript
            .blocks()
            .iter()
            .filter_map(|block| {
                if let Block::Footer { elapsed, .. } = block {
                    Some(*elapsed)
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn a_prompt_during_a_turn_shows_where_the_agent_took_it_in() {
        let transcript = fold(&[
            prompt(0, "1", "Do it"),
            result(0, "1", json!({"messageId": "u1"})),
            says(1, "m1", "Testing."),
            update(
                2,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "Bash", "title": "cargo test"}),
            ),
            prompt(3, "2", "Change of plan"),
            update(
                5,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"}),
            ),
            user_message(5, "u2"),
            result(5, "2", json!({"messageId": "u2"})),
            says(6, "m2", "On it."),
            idle(7),
            prompt(8, "3", "Continue"),
        ]);
        assert_eq!(
            outline(transcript.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Message: Testing.",
                "Bash cargo test: completed []",
                "WfDuringTurn: Change of plan",
                "answer",
                "Message: On it.",
                "footer EndTurn",
                "Wf: Continue",
            ]
        );
        assert_eq!(
            turn_length(&transcript),
            [Some(SignedDuration::from_secs(7))]
        );
    }

    #[test]
    fn a_turn_whose_prompt_was_held_ends_once_and_one_not_taken_in_is_not_shown() {
        let held = fold(&[
            prompt(0, "1", "Do it"),
            says(1, "m1", "Done."),
            prompt(2, "2", "Change of plan"),
            idle(3),
            user_message(4, "u2"),
            says(5, "m2", "On it."),
            idle(6),
            // The answer may come late.
            result(6, "2", json!({"messageId": "u2"})),
        ]);
        assert_eq!(turn_length(&held), [Some(SignedDuration::from_secs(6))]);
        assert_eq!(
            outline(held.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Message: Done.",
                "WfDuringTurn: Change of plan",
                "answer",
                "Message: On it.",
                "footer EndTurn",
            ]
        );
        let dropped = fold(&[
            prompt(0, "1", "Do it"),
            says(1, "m1", "Working."),
            prompt(2, "2", "Change of plan"),
            idle(3),
            entry(
                4,
                Direction::FromAgent,
                json!({"id": "2", "error": {"code": -32800, "message": "Request cancelled"}}),
            ),
        ]);
        assert_eq!(
            outline(dropped.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Message: Working.",
                "footer EndTurn",
            ]
        );
        assert_eq!(turn_length(&dropped), [Some(SignedDuration::from_secs(3))]);
    }

    #[test]
    fn a_turn_a_restart_cut_off_does_not_take_the_next_prompt_in() {
        let transcript = fold(&[
            prompt(0, "1", "Do it"),
            says(1, "m1", "Working."),
            entry(
                9,
                Direction::ToAgent,
                json!({"id": "i", "method": "initialize"}),
            ),
            prompt(10, "2", "wf restarted"),
            says(11, "m2", "Going on."),
            idle(12),
        ]);
        assert_eq!(
            outline(transcript.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Message: Working.",
                "Wf: wf restarted",
                "answer",
                "Message: Going on.",
                "footer EndTurn",
            ]
        );
        assert_eq!(
            turn_length(&transcript),
            [Some(SignedDuration::from_secs(2))]
        );
    }

    #[test]
    fn a_v2_upsert_keeps_what_it_leaves_out_and_clears_what_it_sets_to_null() {
        let transcript = fold(&[
            prompt(0, "1", "Do it"),
            update(
                1,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "Read", "title": "Read notes.txt", "content": [{"type": "content", "content": {"type": "text", "text": "alpha"}}]}),
            ),
            update(
                2,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress"}),
            ),
            update(
                3,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": null, "kind": "read", "content": null}),
            ),
            update(
                4,
                json!({"sessionUpdate": "tool_call_content_chunk", "toolCallId": "c1", "content": {"type": "content", "content": {"type": "text", "text": "be"}}}),
            ),
            update(
                4,
                json!({"sessionUpdate": "tool_call_content_chunk", "toolCallId": "c1", "content": {"type": "content", "content": {"type": "text", "text": "ta"}}}),
            ),
            update(
                5,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "failed"}),
            ),
        ]);
        assert_eq!(
            outline(transcript.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Read Read notes.txt: failed [\"beta\"]"
            ]
        );
    }

    #[test]
    fn a_v2_turn_that_failed_ends_with_its_error_and_an_idle_state_outside_a_turn_shows_nothing() {
        let transcript = fold(&[
            // After `session/resume`, the agent says it is idle.
            update(0, json!({"sessionUpdate": "state_update", "state": "idle"})),
            prompt(1, "1", "Do it"),
            result(1, "1", json!({"messageId": "u1"})),
            update(
                2,
                json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "error", "error": {"code": -32000, "message": "Authentication required"}}),
            ),
            prompt(3, "2", "Again"),
            update(
                4,
                json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled"}),
            ),
        ]);
        assert_eq!(
            outline(transcript.blocks()),
            [
                "Brief: Do it",
                "error Authentication required",
                "Wf: Again",
                "footer Cancelled",
            ]
        );
        assert!(matches!(transcript.now(), Now::Idle));
    }

    #[test]
    fn a_v2_permission_request_has_its_title_and_waits_like_a_v1_one() {
        let request = |seconds, id: &str, subject: Value| {
            entry(
                seconds,
                Direction::FromAgent,
                json!({"id": id, "method": "session/request_permission", "params": {"sessionId": "s", "title": "rm -rf target", "subject": subject, "options": []}}),
            )
        };
        let mut transcript = fold(&[
            prompt(0, "1", "Do it"),
            request(
                1,
                "r1",
                json!({"type": "command", "command": "rm -rf target", "cwd": "/repo", "toolCallId": "c1"}),
            ),
        ]);
        let Now::Calling(call) = transcript.now() else {
            panic!("a call waits");
        };
        assert_eq!(
            (call.name.as_str(), call.title.as_str()),
            ("Run", "rm -rf target")
        );
        assert!(matches!(call.asked, Asked::Waiting));
        for entry in [
            decision(2, Some("c1"), "deny"),
            // One that names no call stands for a call of its own, which its decision ends.
            request(3, "r2", json!({"type": "_unknown"})),
            request(
                4,
                "r3",
                json!({"type": "tool_call", "toolCall": {"toolCallId": "c2", "kind": "edit", "title": "Edit notes.txt"}}),
            ),
            decision(5, None, "allow"),
            decision(5, Some("c2"), "allow"),
            update(
                6,
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c2", "status": "completed"}),
            ),
        ] {
            transcript.push(&entry);
        }
        assert_eq!(
            outline(transcript.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Run rm -rf target: denied []",
                "Permission rm -rf target: allowed []",
                "Edit Edit notes.txt: completed []",
            ]
        );
    }

    #[test]
    fn a_subagent_folds_apart_from_its_parent_until_it_is_idle() {
        let mut transcript = fold(&[
            prompt(0, "1", "Do it"),
            in_session(
                1,
                "s",
                json!({"sessionUpdate": "subagent_update", "sessionId": "child", "title": "Read the notes", "state": {"state": "running"}}),
            ),
            in_session(
                2,
                "child",
                json!({"sessionUpdate": "session_message", "messageId": "p", "senderSessionId": "s", "recipientSessionId": "child", "content": [{"type": "text", "text": "Read notes.txt"}]}),
            ),
            in_session(
                3,
                "child",
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "Read", "title": "Read notes.txt", "status": "pending"}),
            ),
            in_session(
                3,
                "s",
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "Waiting for it."}}),
            ),
        ]);
        let Now::Calling(call) = transcript.now() else {
            panic!("the subagent's call is open");
        };
        assert_eq!(call.title, "Read notes.txt");
        assert!(transcript.open_calls().is_empty());
        assert_eq!(transcript.open_subagents()[0].title, "Read the notes");
        for entry in [
            in_session(
                4,
                "child",
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"}),
            ),
            in_session(
                5,
                "child",
                json!({"sessionUpdate": "session_message", "messageId": "r", "senderSessionId": "child", "recipientSessionId": "s", "content": [{"type": "text", "text": "It says alpha."}]}),
            ),
            in_session(
                6,
                "s",
                json!({"sessionUpdate": "subagent_update", "sessionId": "child", "state": {"state": "idle", "stopReason": "end_turn"}}),
            ),
            // Late, after it is done.
            in_session(
                6,
                "child",
                json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
            ),
            in_session(
                6,
                "child",
                json!({"sessionUpdate": "agent_message_chunk", "messageId": "x", "content": {"type": "text", "text": "late"}}),
            ),
            in_session(
                7,
                "s",
                json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
            ),
        ] {
            transcript.push(&entry);
        }
        assert_eq!(
            outline(transcript.blocks()),
            [
                "Brief: Do it",
                "answer",
                "Message: Waiting for it.",
                "subagent Read the notes EndTurn [\"Agent: Read notes.txt\", \"answer\", \"Read Read notes.txt: completed []\", \"Message: It says alpha.\"]",
                "footer EndTurn",
            ]
        );
        assert!(transcript.open_subagents().is_empty());
    }

    #[test]
    fn a_subagent_still_at_work_when_the_session_ends_is_unfinished() {
        let mut transcript = fold(&[
            prompt(0, "1", "Do it"),
            in_session(
                1,
                "s",
                json!({"sessionUpdate": "subagent_update", "sessionId": "child", "description": "general-purpose"}),
            ),
            in_session(
                2,
                "child",
                json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "name": "Bash", "title": "sleep 100"}),
            ),
        ]);
        assert!(matches!(transcript.now(), Now::Calling(_)));
        transcript.end();
        assert_eq!(
            outline(transcript.blocks()),
            [
                "Brief: Do it",
                "answer",
                "subagent general-purpose unfinished [\"answer\", \"Bash sleep 100: unfinished []\"]",
            ]
        );
    }

    /// As `claude-agent-acp` reports it, with the summary shortened.
    fn compaction(seconds: i64, fields: Value) -> TranscriptEntry {
        let mut fields = fields;
        fields["sessionUpdate"] = json!("compaction_update");
        fields["compactionId"] = json!("96deb2fa");
        update(seconds, fields)
    }

    fn summary_chunk(seconds: i64, text: &str) -> TranscriptEntry {
        update(
            seconds,
            json!({"sessionUpdate": "compaction_summary_chunk", "compactionId": "96deb2fa",
                "content": {"type": "text", "text": text}}),
        )
    }

    fn message(seconds: i64, text: &str) -> TranscriptEntry {
        update(
            seconds,
            json!({"sessionUpdate": "agent_message_chunk", "messageId": "m", "content": {"type": "text", "text": text}}),
        )
    }

    fn limit_notice(seconds: i64) -> TranscriptEntry {
        update(
            seconds,
            json!({"sessionUpdate": "notice", "severity": "error",
                "title": "You've hit your 5-hour limit · resets 1:10am (Europe/Berlin)"}),
        )
    }

    #[test]
    fn a_compaction_reported_several_times_is_one_block_where_it_began() {
        let mut transcript = fold(&[
            prompt(0, "1", "Do it"),
            message(1, "Reading."),
            compaction(2, json!({"status": "in_progress"})),
            message(3, "Going on.\n\n"),
        ]);
        let around = |compaction: &str| {
            [
                "Brief: Do it",
                "answer",
                "Message: Reading.",
                compaction,
                "Message: Going on.",
            ]
            .map(str::to_owned)
        };
        assert_eq!(
            outline(transcript.blocks()),
            around(r#"compaction Running "" None"#)
        );
        let summary = json!([{"type": "text", "text": "## 1. Primary Request and Intent"}, {"type": "text", "text": "Do it"}]);
        let kept = r###""## 1. Primary Request and Intent\nDo it""###;
        for (fields, expected) in [
            (
                json!({"status": "completed", "summary": summary}),
                format!("compaction Completed {kept} None"),
            ),
            // What is left out stays as it is.
            (json!({}), format!("compaction Completed {kept} None")),
            (
                json!({"status": "failed", "error": "Out of tokens"}),
                format!("compaction Failed {kept} Some(\"Out of tokens\")"),
            ),
            // `null` clears.
            (
                json!({"status": null, "summary": null, "error": null}),
                r#"compaction Running "" None"#.to_owned(),
            ),
            (
                json!({"status": "_paused"}),
                r#"compaction Other("_paused") "" None"#.to_owned(),
            ),
        ] {
            transcript.push(&compaction(4, fields));
            assert_eq!(outline(transcript.blocks()), around(&expected));
        }
    }

    #[test]
    fn chunks_of_a_summary_join_and_the_first_may_begin_the_compaction() {
        let mut transcript = fold(&[summary_chunk(0, "## 1. Pri"), summary_chunk(1, "mary\n")]);
        assert_eq!(
            outline(transcript.blocks()),
            [r###"compaction Running "## 1. Primary\n" None"###]
        );
        transcript.push(&compaction(2, json!({"status": "completed"})));
        transcript.push(&summary_chunk(3, "Do it"));
        assert_eq!(
            outline(transcript.blocks()),
            [r###"compaction Completed "## 1. Primary\nDo it" None"###]
        );
    }

    #[test]
    fn a_compaction_still_running_when_the_session_ends_is_unfinished() {
        let mut transcript = fold(&[compaction(0, json!({"status": "in_progress"}))]);
        transcript.end();
        assert_eq!(
            outline(transcript.blocks()),
            [r#"compaction Unfinished "" None"#]
        );
    }

    #[test]
    fn a_notice_has_its_severity_title_and_description() {
        let transcript = fold(&[
            limit_notice(0),
            update(
                1,
                json!({"sessionUpdate": "notice", "severity": "_urgent", "title": "Moved", "description": "To another model"}),
            ),
        ]);
        assert_eq!(
            outline(transcript.blocks()),
            [
                "notice Error You've hit your 5-hour limit · resets 1:10am (Europe/Berlin) None",
                r#"notice Other("_urgent") Moved Some("To another model")"#,
            ]
        );
    }

    #[test]
    fn a_compaction_and_a_notice_leave_the_turn_and_the_agents_words_as_they_are() {
        let asides = || {
            [
                compaction(5, json!({"status": "completed"})),
                limit_notice(5),
            ]
        };
        let idle = |seconds| {
            update(
                seconds,
                json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
            )
        };
        // Outside a turn they open none.
        let mut transcript = fold(&asides());
        assert!(matches!(transcript.now(), Now::Idle));
        transcript.push(&idle(6));
        assert_eq!(transcript.blocks().len(), 2);

        // In one, before the agent answers and after, it goes on until the agent is idle.
        let mut transcript = fold(&[prompt(0, "1", "Do it"), limit_notice(1)]);
        assert!(matches!(transcript.now(), Now::Thinking));
        transcript.push(&message(2, "Done."));
        for aside in asides() {
            transcript.push(&aside);
        }
        assert!(matches!(transcript.now(), Now::Thinking));
        transcript.push(&idle(10));
        let kinds: Vec<String> = outline(transcript.blocks())
            .iter()
            .map(|line| line.split(' ').next().unwrap().to_owned())
            .collect();
        assert_eq!(
            kinds,
            [
                "Brief:",
                "notice",
                "answer",
                "Message:",
                "compaction",
                "notice",
                "footer"
            ]
        );
        assert!(matches!(
            transcript.blocks().last(),
            Some(Block::Footer { elapsed: Some(elapsed), .. }) if elapsed.as_secs() == 10
        ));
    }
}
