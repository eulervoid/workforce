use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use wf_harness::Decider;

use super::*;

/// A domain that is to be decided, and how.
type ToDecide = (Domain, oneshot::Sender<Permission>);

/// Answers of a session whose decisions the test makes.
fn decided_by_the_test() -> (Arc<DomainAnswers>, mpsc::UnboundedReceiver<ToDecide>) {
    let (ask, asked) = mpsc::unbounded_channel();
    let answers = DomainAnswers::new(Box::new(move |domain| {
        let (decide, decided) = oneshot::channel();
        ask.send((domain, decide)).unwrap();
        Box::pin(async move { decision(decided.await.unwrap()) })
    }));
    (answers, asked)
}

fn decision(permission: Permission) -> Decision {
    Decision {
        permission,
        by: Decider::Principal,
        reason: None,
    }
}

fn domain(host: &str) -> Domain {
    Domain::new(host, 443).unwrap()
}

/// What the transcript would say so far.
fn recorded(answers: &DomainAnswers) -> Vec<serde_json::Value> {
    match &answers.lock().transcript {
        Transcript::NotOpen(entries) => entries.iter().map(|entry| entry.message.clone()).collect(),
        Transcript::Open(_) => panic!("no conversation opened"),
    }
}

const PATIENCE: Duration = Duration::from_secs(8);

#[tokio::test(start_paused = true)]
async fn what_nobody_decides_in_time_is_refused_until_it_is_decided_and_then_holds() {
    let (answers, mut asked) = decided_by_the_test();
    let docs = domain("docs.rs");
    assert_eq!(
        answers.answer(docs.clone(), PATIENCE).await,
        Answer::Undecided
    );
    assert_eq!(answers.take_late(), [], "nothing is decided");

    // Another try waits for the same decision.
    let again = tokio::spawn({
        let (answers, docs) = (Arc::clone(&answers), docs.clone());
        async move { answers.answer(docs, PATIENCE).await }
    });
    tokio::task::yield_now().await;
    let (asked_for, decide) = asked.recv().await.unwrap();
    assert_eq!(asked_for, docs);
    decide.send(Permission::Allow).unwrap();
    let allowed = Answer::Decided(decision(Permission::Allow));
    assert_eq!(again.await.unwrap(), allowed);
    assert_eq!(answers.answer(docs.clone(), PATIENCE).await, allowed);
    assert!(asked.try_recv().is_err(), "it was asked about once");

    // The agent is told, as it was refused before.
    answers.until_late().await;
    let late = answers.take_late();
    assert!(decided_text(&late).contains("`docs.rs:443` is allowed now"));
    assert_eq!(answers.take_late(), []);
    answers.not_told(late.clone());
    assert_eq!(answers.take_late(), late);

    let recorded = recorded(&answers);
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert_eq!(recorded[0]["domain"]["host"], "docs.rs");
    assert!(recorded[0]["decision"].is_null());
    assert_eq!(recorded[1]["decision"]["permission"], "allow");
    assert_eq!(recorded[1]["decision"]["by"]["kind"], "principal");
}

#[tokio::test(start_paused = true)]
async fn what_is_decided_in_time_is_answered_at_once_and_not_told() {
    let (answers, mut asked) = decided_by_the_test();
    let answer = tokio::spawn({
        let answers = Arc::clone(&answers);
        async move { answers.answer(domain("tracker.example"), PATIENCE).await }
    });
    let (_, decide) = asked.recv().await.unwrap();
    decide.send(Permission::Deny).unwrap();
    assert_eq!(
        answer.await.unwrap(),
        Answer::Decided(decision(Permission::Deny))
    );
    assert_eq!(answers.take_late(), []);
}

/// Sends `head` and `body` to the socket at `path` and returns the status line and the JSON it
/// answers.
async fn post(path: &Path, head: &str, body: &str) -> (String, serde_json::Value) {
    let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
    let request = format!(
        "{head}Host: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (
        head.lines().next().unwrap().to_string(),
        serde_json::from_str(body).unwrap(),
    )
}

const POST: &str = "POST / HTTP/1.1\r\nX-Nono-Timeout-Secs: 60\r\n";

/// As nono 0.84.0 asks.
fn asks_for(host: &str) -> String {
    serde_json::json!({
        "backend": "wf",
        "request": {
            "capability_type": "network",
            "request_id": "3f0c",
            "session_id": "of-nono",
            "reason": null,
            "child_pid": 0,
            "host": host,
            "port": 443,
            "protocol": "tcp",
            "resolved_ips": [],
        }
    })
    .to_string()
}

/// Allows `docs.rs` and refuses the rest, at once.
fn only_docs() -> Arc<DomainAnswers> {
    DomainAnswers::new(Box::new(|asked| {
        let permission = if asked == domain("docs.rs") {
            Permission::Allow
        } else {
            Permission::Deny
        };
        Box::pin(async move { decision(permission) })
    }))
}

#[tokio::test]
async fn a_sandbox_command_is_answered_over_http_and_only_about_domains() {
    let directory = tempfile::tempdir().unwrap();
    let daemon_socket = directory.path().join("daemon.sock");
    let socket = ApprovalSocket::bind(&daemon_socket, "session").unwrap();
    let server = DomainServer::start(socket, only_docs()).unwrap();
    let path = server.socket().to_path_buf();

    let (status, answer) = post(&path, POST, &asks_for("Docs.rs")).await;
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(answer["decision"], "granted_session");
    let (_, answer) = post(&path, POST, &asks_for("example.com")).await;
    assert_eq!(answer["decision"], "denied_session");
    assert_eq!(answer["reason"], "denied by the principal");

    let command = r#"{"request": {"capability_type": "command", "command": "rm"}}"#;
    for (head, body, status) in [
        (POST, command, "200"),
        (POST, &asks_for("docs.rs\u{1b}[2J"), "200"),
        (POST, "not json", "400"),
        ("GET / HTTP/1.1\r\n", "", "405"),
    ] {
        let (answered, answer) = post(&path, head, body).await;
        assert!(answered.contains(status), "{body}: {answered}");
        assert_eq!(answer["decision"], "denied", "{body}");
    }

    // Once the session is over nobody answers, which a sandbox command takes as a no.
    drop(server);
    assert!(tokio::net::UnixStream::connect(&path).await.is_err());
    assert!(!path.exists());
}

#[tokio::test]
async fn a_daemon_removes_the_sockets_an_earlier_one_left() {
    let directory = tempfile::tempdir().unwrap();
    let daemon_socket = directory.path().join("daemon.sock");
    let socket = ApprovalSocket::bind(&daemon_socket, "session").unwrap();
    let path = socket.path().to_path_buf();
    std::mem::forget(socket);
    remove_sockets(&daemon_socket);
    assert!(!path.exists());
}
