//! Answers the sandbox command of a session whether a domain it does not list may be reached.
//!
//! wf does not filter the network, the sandbox command does. One that can ask does so over HTTP on
//! a Unix socket that the access file names ([`crate::sandbox::AccessFile::approval_socket`]). Each
//! session has a socket of its own, which says who asks. An answer comes soon, as the client of the
//! agent waits for its connection: what is not decided by then is refused, and the agent is told
//! once it is decided.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use jiff::Timestamp;
use serde::Deserialize;
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};
use wf_harness::{Decision, Domain, Permission, Recorder, TranscriptEntry};

/// The header in which the command says how many seconds it waits for the answer.
const TIMEOUT_HEADER: &str = "x-nono-timeout-secs";
/// How long a command that does not say it is taken to wait.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// How much sooner than the command gives up it is answered.
const MARGIN: Duration = Duration::from_secs(2);
/// More than any request has.
const MAX_BODY: usize = 64 * 1024;

/// Decides on a domain, which may take as long as the principal takes.
pub(crate) type Decide =
    Box<dyn Fn(Domain) -> wf_harness::BoxFuture<'static, Decision> + Send + Sync>;

/// What a session is told on the domains it asks for. A decision holds for its whole session.
pub(crate) struct DomainAnswers {
    decide: Decide,
    inner: Mutex<Inner>,
    /// Notified when a decision came after a connection was refused for lack of it.
    late: Notify,
}

struct Inner {
    standing: BTreeMap<Domain, Standing>,
    /// The late decisions the agent was not told.
    untold: Vec<LateDecision>,
    transcript: Transcript,
    deciding: JoinSet<()>,
}

/// Where a domain that was asked for stands.
enum Standing {
    /// Nobody decided yet.
    Undecided {
        /// Whether a connection was refused meanwhile, so that the agent is told the decision.
        refused: bool,
        /// Closed once it is decided.
        decided: watch::Receiver<()>,
    },
    Decided(Decision),
}

/// The transcript of the session, which is open once its harness is: a harness may connect to
/// something as it starts.
enum Transcript {
    NotOpen(Vec<TranscriptEntry>),
    Open(Recorder),
}

impl Transcript {
    fn record(&mut self, entry: TranscriptEntry) {
        match self {
            Transcript::NotOpen(entries) => entries.push(entry),
            Transcript::Open(recorder) => recorder.record(entry),
        }
    }
}

/// A decision on a domain to which a connection was refused before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LateDecision {
    domain: Domain,
    permission: Permission,
}

/// What the agent is told of `decided`.
pub(crate) fn decided_text(decided: &[LateDecision]) -> String {
    let lines: Vec<String> = decided
        .iter()
        .map(|LateDecision { domain, permission }| match permission {
            Permission::Allow => format!("- `{domain}` is allowed now: try again if you need it."),
            Permission::Deny => format!("- `{domain}` stays refused: do without it."),
        })
        .collect();
    format!(
        "Your sandbox refused a connection while it was asked whether to allow it. That is decided \
         now, for the rest of this session:\n{}",
        lines.join("\n")
    )
}

/// What a sandbox command is answered.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    /// For the session.
    Decided(Decision),
    /// Refused this once: nobody decided in time.
    Undecided,
}

impl DomainAnswers {
    pub(crate) fn new(decide: Decide) -> Arc<Self> {
        Arc::new(DomainAnswers {
            decide,
            inner: Mutex::new(Inner {
                standing: BTreeMap::new(),
                untold: Vec::new(),
                transcript: Transcript::NotOpen(Vec::new()),
                deciding: JoinSet::new(),
            }),
            late: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes what is decided into the transcript of `recorder` from now on, after what was
    /// decided so far.
    pub(crate) fn record_with(&self, recorder: Recorder) {
        let mut inner = self.lock();
        let earlier = std::mem::replace(&mut inner.transcript, Transcript::Open(recorder.clone()));
        if let Transcript::NotOpen(entries) = earlier {
            for entry in entries {
                recorder.record(entry);
            }
        }
    }

    /// Takes the late decisions the agent was not told, to tell them.
    pub(crate) fn take_late(&self) -> Vec<LateDecision> {
        std::mem::take(&mut self.lock().untold)
    }

    /// Puts back what [`DomainAnswers::take_late`] gave and the agent did not take in.
    pub(crate) fn not_told(&self, decided: Vec<LateDecision>) {
        self.lock().untold.splice(0..0, decided);
    }

    /// Until there is a late decision that was not there the last time.
    pub(crate) async fn until_late(&self) {
        self.late.notified().await;
    }

    /// The answer for `domain`, which comes within `patience`. All who ask for it wait for one
    /// decision.
    async fn answer(self: &Arc<Self>, domain: Domain, patience: Duration) -> Answer {
        let mut decided = {
            let mut inner = self.lock();
            match inner.standing.get(&domain) {
                Some(Standing::Decided(decision)) => return Answer::Decided(decision.clone()),
                Some(Standing::Undecided { decided, .. }) => decided.clone(),
                None => {
                    let (deciding, decided) = watch::channel(());
                    inner.standing.insert(
                        domain.clone(),
                        Standing::Undecided {
                            refused: false,
                            decided: decided.clone(),
                        },
                    );
                    let (answers, domain) = (Arc::clone(self), domain.clone());
                    inner.deciding.spawn(async move {
                        let decision = (answers.decide)(domain.clone()).await;
                        answers.decided(domain, decision);
                        drop(deciding);
                    });
                    decided
                }
            }
        };
        // It only ever closes, which is an error to `changed`.
        let _ = tokio::time::timeout(patience, decided.changed()).await;
        let mut inner = self.lock();
        let first_refused = match inner.standing.get_mut(&domain) {
            Some(Standing::Decided(decision)) => return Answer::Decided(decision.clone()),
            Some(Standing::Undecided { refused, .. }) => !std::mem::replace(refused, true),
            None => false,
        };
        if first_refused {
            let entry = TranscriptEntry::domain(Timestamp::now(), &domain, None);
            inner.transcript.record(entry);
        }
        Answer::Undecided
    }

    fn decided(&self, domain: Domain, decision: Decision) {
        let mut inner = self.lock();
        let entry = TranscriptEntry::domain(Timestamp::now(), &domain, Some(&decision));
        inner.transcript.record(entry);
        let permission = decision.permission;
        let before = inner
            .standing
            .insert(domain.clone(), Standing::Decided(decision));
        if let Some(Standing::Undecided { refused: true, .. }) = before {
            inner.untold.push(LateDecision { domain, permission });
            self.late.notify_one();
        }
    }
}

/// The socket a sandbox command asks on, removed when this is dropped.
pub(crate) struct ApprovalSocket {
    path: PathBuf,
    listener: std::os::unix::net::UnixListener,
}

/// Where the approval sockets of the daemon that listens on `daemon_socket` are.
fn directory_of_sockets(daemon_socket: &Path) -> PathBuf {
    daemon_socket.with_file_name("approvals")
}

/// Removes the sockets that sessions of an earlier daemon left.
pub(crate) fn remove_sockets(daemon_socket: &Path) {
    let Ok(entries) = std::fs::read_dir(directory_of_sockets(daemon_socket)) else {
        return;
    };
    for entry in entries.flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
}

impl ApprovalSocket {
    /// A socket called `name`, next to that of the daemon: agents write neither there nor above,
    /// so none can put a socket of its own in its place.
    pub(crate) fn bind(daemon_socket: &Path, name: &str) -> std::io::Result<Self> {
        let directory = directory_of_sockets(daemon_socket);
        crate::data_dir::create_private_directory(&directory)?;
        let path = directory.join(format!("{name}.sock"));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        Ok(ApprovalSocket { path, listener })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ApprovalSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Answers on the socket of a session until it is dropped; then nothing is decided any more either.
pub(crate) struct DomainServer {
    socket: ApprovalSocket,
    answers: Arc<DomainAnswers>,
    serving: JoinHandle<()>,
}

impl DomainServer {
    pub(crate) fn start(
        socket: ApprovalSocket,
        answers: Arc<DomainAnswers>,
    ) -> std::io::Result<Self> {
        let listener = socket.listener.try_clone()?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        let serving = tokio::spawn(serve(listener, Arc::clone(&answers)));
        Ok(DomainServer {
            socket,
            answers,
            serving,
        })
    }

    pub(crate) fn socket(&self) -> &Path {
        self.socket.path()
    }
}

impl Drop for DomainServer {
    fn drop(&mut self) {
        self.serving.abort();
        self.answers.lock().deciding.abort_all();
    }
}

async fn serve(listener: tokio::net::UnixListener, answers: Arc<DomainAnswers>) {
    // Dropped with this, which ends them.
    let mut connections = JoinSet::new();
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    tracing::warn!("could not take a connection of a sandbox command: {error}");
                    // Such as too many open files, which does not pass at once.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            },
            Some(_) = connections.join_next() => continue,
        };
        let answers = Arc::clone(&answers);
        connections.spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let answers = Arc::clone(&answers);
                async move { Ok::<_, Infallible>(respond(&answers, request).await) }
            });
            let served = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
            if let Err(error) = served {
                tracing::debug!("a connection of a sandbox command ended: {error}");
            }
        });
    }
}

/// A request of a sandbox command; fields wf does not know are ignored.
#[derive(Deserialize)]
struct ApprovalRequest {
    request: Capability,
}

#[derive(Deserialize)]
#[serde(tag = "capability_type", rename_all = "snake_case")]
enum Capability {
    Network {
        host: String,
        port: u16,
    },
    /// Something else than a domain, which wf does not decide.
    #[serde(other)]
    Other,
}

async fn respond(
    answers: &Arc<DomainAnswers>,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    if request.method() != Method::POST {
        return refused(StatusCode::METHOD_NOT_ALLOWED, "a request is a POST");
    }
    let patience = patience(&request);
    let Ok(body) = Limited::new(request.into_body(), MAX_BODY).collect().await else {
        return refused(StatusCode::BAD_REQUEST, "the request could not be read");
    };
    let domain = match serde_json::from_slice(&body.to_bytes()) {
        Ok(ApprovalRequest {
            request: Capability::Network { host, port },
        }) => Domain::new(&host, port),
        Ok(ApprovalRequest {
            request: Capability::Other,
        }) => return refused(StatusCode::OK, "wf only decides on domains"),
        Err(error) => {
            return refused(
                StatusCode::BAD_REQUEST,
                &format!("the request does not parse: {error}"),
            );
        }
    };
    let Some(domain) = domain else {
        return refused(StatusCode::OK, "that is not the name of a host");
    };
    match answers.answer(domain, patience).await {
        Answer::Decided(Decision {
            permission: Permission::Allow,
            ..
        }) => json(
            StatusCode::OK,
            &serde_json::json!({ "decision": "granted_session" }),
        ),
        Answer::Decided(Decision {
            permission: Permission::Deny,
            by,
            reason,
        }) => {
            let reason = match reason {
                Some(reason) => format!("denied by {by}: {reason}"),
                None => format!("denied by {by}"),
            };
            json(
                StatusCode::OK,
                &serde_json::json!({ "decision": "denied_session", "reason": reason }),
            )
        }
        Answer::Undecided => refused(
            StatusCode::OK,
            "nobody decided yet: the agent is told once somebody did",
        ),
    }
}

/// How long the command is let wait for the answer.
fn patience(request: &Request<Incoming>) -> Duration {
    let timeout = request
        .headers()
        .get(TIMEOUT_HEADER)
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .map_or(DEFAULT_TIMEOUT, Duration::from_secs);
    timeout.saturating_sub(MARGIN)
}

/// Refuses this one connection.
fn refused(status: StatusCode, reason: &str) -> Response<Full<Bytes>> {
    json(
        status,
        &serde_json::json!({ "decision": "denied", "reason": reason }),
    )
}

fn json(status: StatusCode, body: &serde_json::Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests;
