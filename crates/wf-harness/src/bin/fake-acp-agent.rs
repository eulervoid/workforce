//! The scripted ACP agent of the tests of the harness and of the runner: the one fake agent.
//!
//! It speaks ACP v1 and v2, whichever the client asks for; `FAKE_AGENT_PROTOCOL=v1` makes it
//! speak only v1, as an agent does that does not know v2 yet.
//!
//! `FAKE_AGENT_SCRIPT` names a file with one operation per line. Without it the script is
//! [`DEFAULT_SCRIPT`]. Each prompt runs the operations up to the next `turn` and ends the turn
//! with `end_turn`; the next prompt goes on from there. Without operations left a prompt ends at
//! once. In v1 the answer to the prompt ends the turn; in v2 the agent answers the prompt as soon
//! as it gets it, says it is `running`, and ends the turn with an `idle` state.
//!
//! - `say <text>`: an agent message.
//! - `sh <command>`: runs the command with `sh -c` in the directory of the session.
//! - `wf <args>`: runs `$WF_BIN` with the arguments; double quotes group words.
//! - `tool <title>`: announces a tool call.
//! - `commands`: tells the commands it offers, an update about the session and not the turn.
//! - `permission`: asks for a permission and says what the answer was. A cancel while it waits
//!   ends the turn once the request is answered, and so does a request answered `cancelled`. In
//!   v2 the agent itself cancels the request it waits on, with `$/cancel_request`.
//! - `permission <command>`: asks to run the command.
//! - `subagent <text>`: a subagent in a session of its own says the text and goes idle (v2).
//! - `background <command>`: runs the command with `sh -c` in a terminal of its own and goes on
//!   without waiting for it. From then on every state lists what runs in the background (v2),
//!   and the terminal advertises `capabilities.cancel`: `terminal/cancel` kills it. Once it
//!   exits the agent says so, and goes `idle` again with the shorter list.
//! - `wake`, as the first operation of a turn: the agent takes the turn up by itself once a
//!   background command exits, without a prompt (v2).
//! - `hang`: does nothing until the turn is cancelled, then ends it `cancelled`.
//! - `crash`: exits with an error.
//! - `login`: fails the turn with `Authentication required`, as a harness whose login lapsed.
//! - `limit`: fails the turn with a rate limit that says no reset time, as a harness whose usage
//!   limit is reached.
//! - `silent`: does not answer the prompt, nor say anything. Cancelled, it exits without an answer,
//!   as an agent does that is stopped with its daemon before it read the prompt.
//! - `garble`: fails the turn with `Invalid params`, as an agent does that speaks another draft
//!   of v2 than wf.
//! - `usage <input> <output> <cost>`: says the connection cost `<cost>` USD so far, and ends the
//!   turn with `<input>` and `<output>` tokens.
//! - `turn`: ends the turn.
//! - `hold`: holds the prompts that come during this turn until it is idle, see below.
//! - `await-prompt`: waits until a prompt came during this turn that `await-prompt` did not wait
//!   for yet (v2).
//! - `unstartable`, as the first line: exits before it answers `initialize`, as a harness that is
//!   not installed.
//! - `unclean`, as the first line: exits with an error once its standard input closes, as a harness
//!   that was still writing when the connection ended.
//!
//! A prompt that comes while a turn runs is taken in before the next operation (v2): the agent
//! says so with a `user_message`, answers it and goes on in the script. After `hold` it is held
//! instead: the agent goes idle at the end of the turn, then takes it in and runs the operations
//! up to the next `turn` for it. A cancel while the turn hangs answers the held ones with
//! `Request cancelled`. In v1 it waits for the end of the turn, as any prompt.
//!
//! In `sh`, `wf` and `permission` lines, `{item}` is the item named in the prompt, as in
//! `item #k3f9ab`.
//!
//! New sessions offer two models, `fast` and `deep`; `fast` is the default.
//!
//! Each session gets an id of its own and keeps how far it got in the script in
//! `<script>.<session>`. `FAKE_AGENT_REOPENS` set to `resume` or `load` offers that way back into a
//! session in v1, which goes on in the script from there; v2 always offers `session/resume`.
//! Without a script file there is no progress to keep, and any session can be reopened.
//!
//! `FAKE_AGENT_DESCRIPTORS` names a file it writes the descriptors it holds to when it starts, one
//! per line. It tells on its standard error that it got a prompt.
//!
//! `fake-acp-agent --source` prints the source it was built from and exits, so a test can tell
//! a binary built before the last change from one that is up to date.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::process::Command;

use agent_client_protocol::{
    Agent, AgentProtocolRouter, Client, ConnectTo, Error, Stdio, UntypedMessage, v1, v2,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

/// What a prompt does when there is no script: a message, a tool call, and the permission for it.
const DEFAULT_SCRIPT: &str = "say Working on it. \ntool Edit file\npermission";

/// This file, which `--source` prints.
const SOURCE: &str = include_str!("fake-acp-agent.rs");

/// The protocol version a connection speaks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Version {
    V1,
    V2,
}

/// A message of the client: a request with where its answer goes, or a notification.
struct Incoming {
    method: String,
    params: Value,
    /// `None` for a notification.
    answer: Option<oneshot::Sender<Result<Value, Error>>>,
}

/// The connection to the client, in the version it speaks.
#[derive(Clone)]
enum Connection {
    V1(v1::ConnectionTo<Client>),
    V2(v2::ConnectionTo<Client>),
}

impl Connection {
    fn version(&self) -> Version {
        match self {
            Connection::V1(_) => Version::V1,
            Connection::V2(_) => Version::V2,
        }
    }

    fn notify(&self, method: &str, params: Value) {
        let message = UntypedMessage::new(method, params).unwrap();
        match self {
            Connection::V1(connection) => connection.send_notification(message),
            Connection::V2(connection) => connection.send_notification(message),
        }
        .unwrap();
    }

    /// Sends a request and waits for its answer; a message of `incoming` that comes meanwhile is
    /// given to `meanwhile`, and when it returns true the request is cancelled (v2).
    async fn request(
        &self,
        method: &str,
        params: Value,
        incoming: &mut mpsc::UnboundedReceiver<Incoming>,
        mut meanwhile: impl FnMut(Incoming) -> bool,
    ) -> Result<Value, Error> {
        let message = UntypedMessage::new(method, params).unwrap();
        let (mut sent, cancel): (agent_client_protocol::BoxFuture<'_, _>, _) = match self {
            Connection::V1(connection) => {
                let sent = connection.send_request(message);
                (Box::pin(sent.block_task()), None)
            }
            Connection::V2(connection) => {
                let sent = connection.send_request(message);
                let cancel = sent.cancellation_handle();
                (Box::pin(sent.block_task()), Some(cancel))
            }
        };
        loop {
            tokio::select! {
                answer = &mut sent => return answer,
                Some(message) = incoming.recv() => {
                    if meanwhile(message) && let Some(cancel) = &cancel {
                        cancel.cancel().unwrap();
                    }
                }
            }
        }
    }
}

/// An implementation of the agent in one version: every message of the client goes to the
/// script, which runs once the connection serves.
macro_rules! scripted {
    ($builder:expr, $version:ident, $variant:ident, $agent:expr) => {{
        let (sender, incoming) = mpsc::unbounded_channel::<Incoming>();
        let requests = sender.clone();
        let agent = $agent;
        $builder
            .on_receive_request(
                async move |request: UntypedMessage,
                            responder: $version::Responder<Value>,
                            connection: $version::ConnectionTo<Client>| {
                    let (answer, answered) = oneshot::channel();
                    let _ = requests.send(Incoming {
                        method: request.method,
                        params: request.params,
                        answer: Some(answer),
                    });
                    connection.spawn(async move {
                        match answered.await {
                            Ok(result) => responder.respond_with_result(result),
                            // A request the script never answers stays open.
                            Err(_) => std::future::pending().await,
                        }
                    })?;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notification: UntypedMessage,
                            _connection: $version::ConnectionTo<Client>| {
                    let _ = sender.send(Incoming {
                        method: notification.method,
                        params: notification.params,
                        answer: None,
                    });
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .with_spawned(async move |connection: $version::ConnectionTo<Client>| {
                agent.run(Connection::$variant(connection), incoming).await;
                Ok(())
            })
    }};
}

/// What the script needs to know about the environment it runs in.
struct Script {
    path: String,
    operations: Vec<String>,
    reopens: String,
}

/// Splits on whitespace, keeping what is inside double quotes together.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    for character in line.chars() {
        match character {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            character if character.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            character => {
                current.push(character);
                started = true;
            }
        }
    }
    if started {
        words.push(current);
    }
    words
}

/// Runs `work`, which waits on a process, off the connection: the connection runs the script in
/// its own task, and sends nothing while that task is blocked.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(work).await.unwrap()
}

/// The descriptors this process holds. They are looked up one by one, as reading `/dev/fd`
/// would hold one more, and by duplicating each: on macOS `stat` on `/dev/fd/N` now and then
/// fails with EBADF for a pipe that is open.
fn descriptors() -> Vec<String> {
    (0..4096)
        .filter(|&descriptor| {
            // SAFETY: the descriptor is only duplicated, and the duplicate closed right away.
            unsafe { std::os::fd::BorrowedFd::borrow_raw(descriptor) }
                .try_clone_to_owned()
                .is_ok()
        })
        .map(|descriptor| descriptor.to_string())
        .collect()
}

/// Where a session keeps how many operations of the script it has run.
fn progress_file(script: &str, session: &str) -> String {
    format!("{script}.{session}")
}

/// The options of a session: its model, set to `model`.
fn config_options(version: Version, model: &str) -> Value {
    let id = match version {
        Version::V1 => "id",
        Version::V2 => "configId",
    };
    json!([{
        id: "model", "name": "Model", "category": "model",
        "type": "select", "currentValue": model,
        "options": [
            {"value": "fast", "name": "Fast"},
            {"value": "deep", "name": "Deep"},
        ],
    }])
}

/// How a turn ends.
enum Stop {
    /// With a stop reason and the tokens of the turn, if the script said.
    Reason(&'static str, Option<Value>),
    Failed(Value),
}

/// One run of the agent over one connection.
struct Session<'a> {
    script: &'a Script,
    connection: Connection,
    id: String,
    directory: PathBuf,
    /// How many operations of the script ran.
    done: usize,
    item: String,
    messages: usize,
    tool_calls: usize,
    /// Requests that are never answered, kept so that they stay open.
    unanswered: Vec<oneshot::Sender<Result<Value, Error>>>,
    /// The background commands that run, by terminal id, with their process id; `None` until
    /// one was started, and the states do not list them.
    background: Option<BTreeMap<String, u32>>,
    terminals: usize,
    /// Tells the id of each background terminal whose command exited.
    exited: mpsc::UnboundedSender<String>,
    /// Messages that came during a turn and are not about it.
    postponed: VecDeque<Incoming>,
    /// Whether the prompts that come during the turn are held.
    holds: bool,
    held: Vec<FurtherPrompt>,
    /// How many prompts came during the turn that `await-prompt` did not wait for yet.
    unawaited: usize,
}

/// A prompt that came while a turn ran (v2).
struct FurtherPrompt {
    prompt: Value,
    answer: oneshot::Sender<Result<Value, Error>>,
}

impl Script {
    async fn run(&self, connection: Connection, mut incoming: mpsc::UnboundedReceiver<Incoming>) {
        let (exited, mut exits) = mpsc::unbounded_channel();
        let mut session = Session {
            script: self,
            connection,
            id: String::new(),
            directory: std::env::current_dir().unwrap(),
            done: 0,
            item: String::new(),
            messages: 0,
            tool_calls: 0,
            unanswered: Vec::new(),
            background: None,
            terminals: 0,
            exited,
            postponed: VecDeque::new(),
            holds: false,
            held: Vec::new(),
            unawaited: 0,
        };
        loop {
            if let Some(message) = session.postponed.pop_front() {
                session.receive(message, &mut incoming).await;
                continue;
            }
            tokio::select! {
                message = incoming.recv() => match message {
                    Some(message) => session.receive(message, &mut incoming).await,
                    None => break,
                },
                Some(terminal) = exits.recv() => session.exited(&terminal, &mut incoming).await,
            }
        }
    }
}

impl Session<'_> {
    fn version(&self) -> Version {
        self.connection.version()
    }

    fn update(&self, session: &str, update: Value) {
        self.connection.notify(
            "session/update",
            json!({"sessionId": session, "update": update}),
        );
    }

    /// An agent message of its own, in one chunk.
    fn say(&mut self, text: &str) {
        self.messages += 1;
        self.update(
            &self.id,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "messageId": format!("message-{}", self.messages),
                "content": {"type": "text", "text": text},
            }),
        );
    }

    fn state(&self, state: Value) {
        if self.version() == Version::V2 {
            let mut update = json!({"sessionUpdate": "state_update"});
            update
                .as_object_mut()
                .unwrap()
                .extend(state.as_object().unwrap().clone());
            if let Some(background) = &self.background {
                update["background"] = background
                    .keys()
                    .map(|terminal| json!({"type": "terminal", "terminalId": terminal}))
                    .collect();
            }
            self.update(&self.id, update);
        }
    }

    /// Starts `command` in a background terminal.
    fn start_background(&mut self, command: &str) {
        self.terminals += 1;
        let terminal = format!("term-{}", self.terminals);
        let mut child = Command::new("sh")
            .args(["-c", command])
            .current_dir(&self.directory)
            .spawn()
            .unwrap();
        self.background
            .get_or_insert_default()
            .insert(terminal.clone(), child.id());
        if self.version() == Version::V2 {
            self.update(
                &self.id,
                json!({
                    "sessionUpdate": "terminal_update", "terminalId": terminal,
                    "command": command, "capabilities": {"cancel": {}},
                }),
            );
        }
        let exited = self.exited.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = exited.send(terminal);
        });
    }

    /// A background command exited: the agent says so, and takes up a turn by itself if the
    /// script says `wake`.
    async fn exited(&mut self, terminal: &str, incoming: &mut mpsc::UnboundedReceiver<Incoming>) {
        if let Some(background) = &mut self.background {
            background.remove(terminal);
        }
        if self.version() == Version::V1 {
            return;
        }
        self.update(
            &self.id,
            json!({
                "sessionUpdate": "terminal_update", "terminalId": terminal,
                "exitStatus": {"exitCode": 0}, "capabilities": null,
            }),
        );
        if self.next_operation() == Some("wake") {
            self.done += 1;
            self.keep_progress();
            self.state(json!({"state": "running"}));
            if let Some(stop) = self.turn(incoming).await {
                self.finish(stop, incoming).await;
            }
        } else {
            self.state(json!({"state": "idle"}));
        }
    }

    /// A new tool call the agent announces.
    fn tool_call(&mut self, title: &str) {
        self.tool_calls += 1;
        let kind = match self.version() {
            Version::V1 => "tool_call",
            Version::V2 => "tool_call_update",
        };
        self.update(
            &self.id,
            json!({
                "sessionUpdate": kind,
                "toolCallId": format!("call-{}", self.tool_calls),
                "title": title,
                "status": "pending",
            }),
        );
    }

    async fn receive(
        &mut self,
        message: Incoming,
        incoming: &mut mpsc::UnboundedReceiver<Incoming>,
    ) {
        let Incoming {
            method,
            params,
            answer,
        } = message;
        if method == "session/prompt" {
            if let Some(answer) = answer {
                self.prompt(&params, answer, incoming).await;
            }
            return;
        }
        let reply = |result: Result<Value, Error>| {
            if let Some(answer) = answer {
                let _ = answer.send(result);
            }
        };
        match method.as_str() {
            "initialize" => reply(Ok(match self.version() {
                Version::V1 => json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": self.script.reopens == "load",
                        "sessionCapabilities": if self.script.reopens == "resume" {
                            json!({"resume": {}})
                        } else {
                            json!({})
                        },
                    },
                }),
                Version::V2 => json!({
                    "protocolVersion": 2,
                    "info": {"name": "fake-acp-agent", "version": "0"},
                    "capabilities": {"session": {}},
                }),
            })),
            "session/new" => {
                if let Some(cwd) = params["cwd"].as_str() {
                    self.directory = cwd.into();
                }
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                self.id = format!("fake-{}-{nanos}", std::process::id());
                reply(Ok(json!({
                    "sessionId": self.id,
                    "configOptions": config_options(self.version(), "fast"),
                })));
            }
            "session/set_config_option" => {
                let model = params["value"].as_str().unwrap();
                reply(Ok(
                    json!({"configOptions": config_options(self.version(), model)}),
                ));
            }
            "session/resume" | "session/load" => {
                if let Some(cwd) = params["cwd"].as_str() {
                    self.directory = cwd.into();
                }
                self.id = params["sessionId"].as_str().unwrap().to_string();
                if self.script.path.is_empty() {
                    self.done = 0;
                } else {
                    let Ok(progress) =
                        std::fs::read_to_string(progress_file(&self.script.path, &self.id))
                    else {
                        reply(Err(Error::new(-32002, "no such session")));
                        return;
                    };
                    self.done = progress.trim().parse().unwrap();
                }
                if method == "session/load" {
                    self.say("what was said before");
                }
                self.state(json!({"state": "idle"}));
                reply(Ok(json!({})));
            }
            "session/cancel" if !self.unanswered.is_empty() => std::process::exit(0),
            "terminal/cancel" => {
                let running = params["terminalId"]
                    .as_str()
                    .and_then(|terminal| self.background.as_ref()?.get(terminal));
                match running {
                    Some(process) => {
                        Command::new("kill")
                            .arg(process.to_string())
                            .status()
                            .unwrap();
                        reply(Ok(json!({})));
                    }
                    None => reply(Err(Error::invalid_params())),
                }
            }
            _ => reply(Err(Error::method_not_found())),
        }
    }

    async fn prompt(
        &mut self,
        params: &Value,
        answer: oneshot::Sender<Result<Value, Error>>,
        incoming: &mut mpsc::UnboundedReceiver<Incoming>,
    ) {
        eprintln!("fake agent got a prompt");
        let prompt = params["prompt"].to_string();
        if let Some((_, rest)) = prompt.split_once("item #") {
            self.item = rest
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect();
        }
        let answer = match self.version() {
            Version::V1 => Some(answer),
            Version::V2 => {
                if self.next_operation() == Some("silent") {
                    self.unanswered.push(answer);
                    self.done += 1;
                    self.keep_progress();
                    return;
                }
                self.messages += 1;
                let _ = answer.send(Ok(
                    json!({"messageId": format!("message-{}", self.messages)}),
                ));
                self.state(json!({"state": "running"}));
                None
            }
        };
        let Some(stop) = self.turn(incoming).await else {
            // `silent`: the prompt is never answered.
            if let Some(answer) = answer {
                self.unanswered.push(answer);
            }
            return;
        };
        match answer {
            Some(answer) => self.end(stop, Some(answer)),
            None => self.finish(stop, incoming).await,
        }
    }

    /// Ends a v2 turn, then takes in the prompts it held and goes on with them.
    async fn finish(&mut self, stop: Stop, incoming: &mut mpsc::UnboundedReceiver<Incoming>) {
        self.end(stop, None);
        while !self.held.is_empty() {
            self.holds = false;
            for further in std::mem::take(&mut self.held) {
                self.take_in(further);
            }
            self.state(json!({"state": "running"}));
            let Some(stop) = self.turn(incoming).await else {
                return;
            };
            self.end(stop, None);
        }
    }

    fn take_in(&mut self, further: FurtherPrompt) {
        self.messages += 1;
        let message = format!("message-{}", self.messages);
        self.update(
            &self.id,
            json!({"sessionUpdate": "user_message", "messageId": message, "content": further.prompt}),
        );
        let _ = further.answer.send(Ok(json!({"messageId": message})));
    }

    /// Takes in or holds `message` if it is a prompt during a v2 turn; gives back any other.
    fn further(&mut self, message: Incoming) -> Option<Incoming> {
        if self.version() == Version::V1 || message.method != "session/prompt" {
            return Some(message);
        }
        let answer = message.answer?;
        let further = FurtherPrompt {
            prompt: message.params["prompt"].clone(),
            answer,
        };
        self.unawaited += 1;
        if self.holds {
            self.held.push(further);
        } else {
            self.take_in(further);
        }
        None
    }

    /// Answers the prompts it holds, now that the turn is cancelled.
    fn drop_held(&mut self) {
        for further in std::mem::take(&mut self.held) {
            let _ = further.answer.send(Err(Error::request_cancelled()));
        }
    }

    fn next_operation(&self) -> Option<&str> {
        let operation = self.script.operations.get(self.done)?;
        Some(
            operation
                .split_once(' ')
                .map_or(operation.as_str(), |(name, _)| name),
        )
    }

    fn keep_progress(&self) {
        if !self.script.path.is_empty() {
            std::fs::write(
                progress_file(&self.script.path, &self.id),
                self.done.to_string(),
            )
            .unwrap();
        }
    }

    /// Ends the turn: in v1 by answering the prompt, in v2 with an idle state.
    fn end(&self, stop: Stop, answer: Option<oneshot::Sender<Result<Value, Error>>>) {
        match (answer, stop) {
            (Some(answer), Stop::Reason(reason, usage)) => {
                let _ = answer.send(Ok(stop_result(reason, usage)));
            }
            (Some(answer), Stop::Failed(error)) => {
                let _ = answer.send(Err(serde_json::from_value(error).unwrap()));
            }
            (None, Stop::Reason(reason, usage)) => {
                let mut idle = stop_result(reason, usage);
                idle["state"] = json!("idle");
                self.state(idle);
            }
            (None, Stop::Failed(error)) => {
                self.state(json!({"state": "idle", "stopReason": "error", "error": error}));
            }
        }
    }

    /// Runs the operations of one turn; `None` when the turn is left without an end.
    async fn turn(&mut self, incoming: &mut mpsc::UnboundedReceiver<Incoming>) -> Option<Stop> {
        let mut usage = None;
        self.unawaited = 0;
        let stop = loop {
            while let Ok(message) = incoming.try_recv() {
                if let Some(other) = self.further(message) {
                    self.postponed.push_back(other);
                }
            }
            let Some(operation) = self.script.operations.get(self.done).cloned() else {
                break Stop::Reason("end_turn", None);
            };
            self.done += 1;
            self.keep_progress();
            let (name, rest) = operation.split_once(' ').unwrap_or((&operation, ""));
            match name {
                "say" => self.say(rest),
                "tool" => self.tool_call(rest),
                "background" => self.start_background(rest),
                // The background command exited before the turn was prompted.
                "wake" => {}
                "commands" => self.update(
                    &self.id,
                    json!({
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [{"name": "review", "description": "Reviews the changes"}],
                    }),
                ),
                "silent" => return None,
                "sh" => {
                    let mut command = Command::new("sh");
                    command
                        .args(["-c", &rest.replace("{item}", &self.item)])
                        .current_dir(&self.directory);
                    let status = blocking(move || command.status().unwrap()).await;
                    if !status.success() {
                        self.say(&format!("sh failed: {rest}"));
                    }
                }
                "wf" => {
                    let mut command = Command::new(std::env::var("WF_BIN").unwrap());
                    command
                        .args(words(&rest.replace("{item}", &self.item)))
                        .current_dir(&self.directory);
                    let output = blocking(move || command.output().unwrap()).await;
                    self.say(&format!(
                        "wf {rest}: {} {}",
                        String::from_utf8_lossy(&output.stdout).trim(),
                        String::from_utf8_lossy(&output.stderr).trim()
                    ));
                }
                "permission" => {
                    let (chosen, cancelled) = self.permission(rest, incoming).await;
                    self.say(&format!("permission: {chosen}"));
                    if cancelled || chosen == "cancelled" {
                        break Stop::Reason("cancelled", None);
                    }
                }
                "subagent" => {
                    let child = format!("{}-child", self.id);
                    self.update(
                        &self.id,
                        json!({"sessionUpdate": "subagent_update", "sessionId": child, "title": "Helper"}),
                    );
                    self.update(&child, json!({"sessionUpdate": "state_update", "state": "running"}));
                    self.update(
                        &child,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "messageId": "child-message",
                            "content": {"type": "text", "text": rest},
                        }),
                    );
                    self.update(
                        &child,
                        json!({"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}),
                    );
                }
                "hold" => self.holds = true,
                "await-prompt" => {
                    while self.unawaited == 0 {
                        let message = incoming.recv().await?;
                        if let Some(other) = self.further(message) {
                            self.postponed.push_back(other);
                        }
                    }
                    self.unawaited -= 1;
                }
                "hang" => {
                    loop {
                        let message = match self.postponed.pop_front() {
                            Some(message) => message,
                            None => match incoming.recv().await {
                                Some(message) => message,
                                None => break,
                            },
                        };
                        if let Some(other) = self.further(message)
                            && other.method == "session/cancel"
                        {
                            break;
                        }
                    }
                    self.drop_held();
                    break Stop::Reason("cancelled", None);
                }
                "crash" => std::process::exit(1),
                "login" => {
                    break Stop::Failed(json!({"code": -32000, "message": "Authentication required"}));
                }
                "garble" => {
                    break Stop::Failed(json!({"code": -32602, "message": "Invalid params"}));
                }
                "limit" => {
                    break Stop::Failed(json!({
                        "code": -32603,
                        "message": "You've hit your session limit",
                        "data": {"errorKind": "rate_limit"},
                    }));
                }
                "usage" => {
                    let numbers: Vec<&str> = rest.split_whitespace().collect();
                    let [input, output, cost] = numbers[..] else {
                        panic!("usage <input> <output> <cost>");
                    };
                    self.update(
                        &self.id,
                        json!({
                            "sessionUpdate": "usage_update", "used": 1000, "size": 200000,
                            "cost": {"amount": cost.parse::<f64>().unwrap(), "currency": "USD"},
                        }),
                    );
                    usage = Some(json!({
                        "inputTokens": input.parse::<u64>().unwrap(),
                        "outputTokens": output.parse::<u64>().unwrap(),
                    }));
                }
                "turn" => break Stop::Reason("end_turn", None),
                other => panic!("unknown operation {other}"),
            }
        };
        Some(match stop {
            Stop::Reason(reason, _) => Stop::Reason(reason, usage),
            failed @ Stop::Failed(_) => failed,
        })
    }

    /// Asks for a permission; the option chosen, and whether the turn was cancelled meanwhile.
    async fn permission(
        &mut self,
        command: &str,
        incoming: &mut mpsc::UnboundedReceiver<Incoming>,
    ) -> (String, bool) {
        self.tool_calls += 1;
        let tool_call_id = format!("call-{}", self.tool_calls);
        let command = command.replace("{item}", &self.item);
        let options = json!([
            {"optionId": "yes", "name": "Yes", "kind": "allow_once"},
            {"optionId": "no", "name": "No", "kind": "reject_once"},
        ]);
        let params = match self.version() {
            Version::V1 => {
                let tool_call = if command.is_empty() {
                    json!({"toolCallId": tool_call_id, "title": "Edit file"})
                } else {
                    json!({
                        "toolCallId": tool_call_id, "title": command, "kind": "execute",
                        "rawInput": {"command": command},
                    })
                };
                json!({"sessionId": self.id, "toolCall": tool_call, "options": options})
            }
            Version::V2 => {
                let (title, subject) = if command.is_empty() {
                    (
                        "Edit file",
                        // No kind, as the v1 request has none: both ask the same.
                        json!({"type": "tool_call", "toolCall": {"toolCallId": tool_call_id}}),
                    )
                } else {
                    (
                        command.as_str(),
                        json!({
                            "type": "command", "command": command,
                            "cwd": self.directory, "toolCallId": tool_call_id,
                        }),
                    )
                };
                self.state(json!({"state": "requires_action"}));
                json!({"sessionId": self.id, "title": title, "subject": subject, "options": options})
            }
        };
        // As ACP asks, a cancel does not end the wait: in v1 the client answers the request
        // `cancelled`, in v2 the agent cancels the request, and the turn then ends cancelled.
        let mut cancelled = false;
        let mut meanwhile = Vec::new();
        let answer = self
            .connection
            .clone()
            .request("session/request_permission", params, incoming, |message| {
                let cancel = message.method == "session/cancel";
                cancelled |= cancel;
                meanwhile.push(message);
                cancel
            })
            .await;
        for message in meanwhile {
            // The cancel is over with the request.
            self.further(message);
        }
        if cancelled {
            self.drop_held();
        }
        self.state(json!({"state": "running"}));
        let chosen = match answer {
            Ok(answer) => match &answer["outcome"] {
                outcome if outcome["outcome"] == "cancelled" => "cancelled".to_string(),
                outcome => outcome["optionId"]
                    .as_str()
                    .unwrap_or("cancelled")
                    .to_string(),
            },
            Err(_) => "cancelled".to_string(),
        };
        (chosen, cancelled)
    }
}

/// The stop reason and the tokens of a turn, as v1 answers a prompt and v2 says when it goes idle.
fn stop_result(reason: &str, usage: Option<Value>) -> Value {
    let mut result = json!({"stopReason": reason});
    if let Some(usage) = usage {
        result["usage"] = usage;
    }
    result
}

fn main() -> Result<(), Error> {
    if std::env::args().nth(1).as_deref() == Some("--source") {
        print!("{SOURCE}");
        return Ok(());
    }
    // Before the runtime opens descriptors of its own.
    if let Ok(path) = std::env::var("FAKE_AGENT_DESCRIPTORS") {
        std::fs::write(path, descriptors().join("\n")).unwrap();
    }
    let path = std::env::var("FAKE_AGENT_SCRIPT").unwrap_or_default();
    let text = if path.is_empty() {
        DEFAULT_SCRIPT.to_string()
    } else {
        std::fs::read_to_string(&path).unwrap_or_default()
    };
    let operations: Vec<String> = text.lines().map(str::to_string).collect();
    if operations
        .first()
        .is_some_and(|operation| operation == "unstartable")
    {
        std::process::exit(127);
    }
    let script = |path: &str| Script {
        path: path.to_string(),
        operations: operations.clone(),
        reopens: std::env::var("FAKE_AGENT_REOPENS").unwrap_or_default(),
    };
    let mut router =
        AgentProtocolRouter::new().with_v1(scripted!(Agent.v1(), v1, V1, script(&path)));
    if std::env::var("FAKE_AGENT_PROTOCOL").as_deref() != Ok("v1") {
        router = router.with_v2(scripted!(Agent.v2(), v2, V2, script(&path)));
    }
    let served = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(router.connect_to(Stdio::new()));
    if operations
        .first()
        .is_some_and(|operation| operation == "unclean")
    {
        std::process::exit(1);
    }
    served
}
