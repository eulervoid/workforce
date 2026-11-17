//! The forge that hosts the origin under merge mode `origin`: where wf opens a pull request for an
//! item's branch, reads what became of it and turns on auto-merge. GitHub is the only one, reached
//! through the `gh` CLI.
//!
//! It lives beside git because it is the same boundary: the host of the repository, which wf only
//! reaches by running a program, and which another forge could replace.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Deserialize;
use wait_timeout::ChildExt;
use wf_core::policy::RemoteUrl;
use wf_core::session::{CommitId, GitOid};

/// A pull request on the forge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    /// Its number in the repository, which names it to the forge.
    pub number: u64,
    /// Where the principal sees it.
    pub url: String,
}

/// What became of a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullRequestState {
    Open {
        mergeable: Mergeable,
    },
    /// Merged into the target as `commit`: a merge, or the last commit a squash or rebase made.
    Merged {
        commit: CommitId,
    },
    /// Closed without merging.
    Closed,
}

/// Whether an open pull request merges into its target without conflicts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mergeable {
    Yes,
    Conflicting,
    /// The forge is still working it out, as after the target or the branch moved; ask again later.
    Unknown,
}

/// What wf needs of a forge.
pub trait Forge: Send + Sync {
    /// Opens a pull request of `branch` into `target`. When `branch` has an open pull request
    /// already, whatever its target, that one is returned and nothing is opened.
    fn open(
        &self,
        branch: &str,
        target: &str,
        title: &str,
        body: &str,
    ) -> Result<PullRequest, ForgeError>;

    fn state(&self, pull_request: &PullRequest) -> Result<PullRequestState, ForgeError>;

    /// Has the forge merge the pull request once its checks and reviews allow.
    fn enable_auto_merge(&self, pull_request: &PullRequest) -> Result<(), ForgeError>;
}

#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("`gh` is not installed or not on PATH; wf reaches GitHub through it")]
    GhMissing,
    #[error("`gh` is not logged in to GitHub; run `gh auth login`")]
    NotLoggedIn,
    #[error(
        "GitHub has no repository `{repository}`, or `gh`'s account may not do this in it: {stderr}"
    )]
    RepositoryUnavailable { repository: String, stderr: String },
    #[error("cannot reach GitHub: {stderr}")]
    Network { stderr: String },
    #[error("`gh {command}` did not finish within {} s", .after.as_secs())]
    TimedOut { command: String, after: Duration },
    #[error("cannot run `gh`")]
    Spawn(#[source] std::io::Error),
    #[error("`gh {command}` failed: {stderr}")]
    Gh { command: String, stderr: String },
    #[error("unexpected output from `gh {command}`: {output}")]
    UnexpectedOutput { command: String, output: String },
}

/// How long one `gh` command may take: a few requests to GitHub.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The `gh` exit code of a command that needs authentication (`gh help exit-codes`).
const EXIT_NOT_LOGGED_IN: i32 = 4;

/// GitHub, through the `gh` CLI, for one repository.
#[derive(Clone, Debug)]
pub struct GhCli {
    /// The repository as `gh --repo` takes it: `gh` reads URLs and the scp-like form.
    repository: RemoteUrl,
    program: PathBuf,
    timeout: Duration,
}

impl GhCli {
    /// `gh` as `PATH` finds it.
    pub fn new(repository: RemoteUrl) -> Self {
        Self {
            repository,
            program: PathBuf::from("gh"),
            timeout: TIMEOUT,
        }
    }

    /// Whether `gh` is there and has an account for GitHub, without asking GitHub: what `gh` has
    /// stored or `GH_TOKEN` gives. The token it prints is never read.
    pub fn logged_in(&self) -> Result<(), ForgeError> {
        self.run(&["auth", "token"], Stdio::null()).map(drop)
    }

    /// Runs `gh` with `args` and returns its standard output, with `stdout` as where it goes.
    fn run(&self, args: &[&str], stdout: Stdio) -> Result<String, ForgeError> {
        let command = args.join(" ");
        let mut command_line = Command::new(&self.program);
        command_line
            .args(args)
            // Never a prompt, nor a notice of a newer version, nor color in what is parsed.
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            .env_remove("GH_FORCE_TTY")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("GH_REPO")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped());
        crate::git::inherit_only_stdio(&mut command_line);
        let mut child = command_line.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ForgeError::GhMissing
            } else {
                ForgeError::Spawn(error)
            }
        })?;
        // Read beside the waiting, so that `gh` never blocks on a full pipe.
        let stdout = child.stdout.take().map(read_in_background);
        let stderr = child.stderr.take().map(read_in_background);
        let Some(status) = child
            .wait_timeout(self.timeout)
            .map_err(ForgeError::Spawn)?
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ForgeError::TimedOut {
                command,
                after: self.timeout,
            });
        };
        let stdout = stdout.map(joined).unwrap_or_default();
        let stderr = stderr.map(joined).unwrap_or_default();
        if status.success() {
            return Ok(stdout);
        }
        Err(failure(
            &self.repository,
            command,
            status.code(),
            stderr.trim(),
        ))
    }

    /// Runs `gh` with `args` and parses its JSON output as a `T`.
    fn run_json<T: serde::de::DeserializeOwned>(&self, args: &[&str]) -> Result<T, ForgeError> {
        let output = self.run(args, Stdio::piped())?;
        serde_json::from_str(&output).map_err(|_| ForgeError::UnexpectedOutput {
            command: args.join(" "),
            output: output.trim().to_string(),
        })
    }

    /// The open pull request of `branch`, if it has one.
    fn open_pull_request(&self, branch: &str) -> Result<Option<PullRequest>, ForgeError> {
        let found: Vec<ListedPullRequest> = self.run_json(&[
            "pr",
            "list",
            &format!("--repo={}", self.repository),
            &format!("--head={branch}"),
            "--state=open",
            "--json=number,url",
        ])?;
        Ok(found.into_iter().next().map(|listed| PullRequest {
            number: listed.number,
            url: listed.url,
        }))
    }
}

impl Forge for GhCli {
    fn open(
        &self,
        branch: &str,
        target: &str,
        title: &str,
        body: &str,
    ) -> Result<PullRequest, ForgeError> {
        if let Some(open) = self.open_pull_request(branch)? {
            return Ok(open);
        }
        // `--head` keeps `gh` from pushing or forking; `create` has no `--json` and prints the
        // URL of the pull request, whose last segment is its number.
        let args = [
            "pr".to_string(),
            "create".to_string(),
            format!("--repo={}", self.repository),
            format!("--head={branch}"),
            format!("--base={target}"),
            format!("--title={title}"),
            format!("--body={body}"),
        ];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self.run(&args, Stdio::piped())?;
        let url = output.lines().map(str::trim).rfind(|line| !line.is_empty());
        let number = url
            .and_then(|url| url.rsplit('/').next())
            .and_then(|number| number.parse().ok());
        match (url, number) {
            (Some(url), Some(number)) => Ok(PullRequest {
                number,
                url: url.to_string(),
            }),
            _ => Err(ForgeError::UnexpectedOutput {
                command: "pr create".to_string(),
                output: output.trim().to_string(),
            }),
        }
    }

    fn state(&self, pull_request: &PullRequest) -> Result<PullRequestState, ForgeError> {
        let args = [
            "pr",
            "view",
            &pull_request.number.to_string(),
            &format!("--repo={}", self.repository),
            "--json=state,mergeable,mergeCommit",
        ];
        let viewed: ViewedPullRequest = self.run_json(&args)?;
        let unexpected = || ForgeError::UnexpectedOutput {
            command: args.join(" "),
            output: format!("{viewed:?}"),
        };
        Ok(match viewed.state {
            ViewedState::Open => PullRequestState::Open {
                mergeable: match viewed.mergeable {
                    ViewedMergeable::Mergeable => Mergeable::Yes,
                    ViewedMergeable::Conflicting => Mergeable::Conflicting,
                    ViewedMergeable::Unknown => Mergeable::Unknown,
                },
            },
            ViewedState::Merged => {
                let commit = viewed.merge_commit.as_ref().ok_or_else(unexpected)?;
                let oid: GitOid = commit.oid.parse().map_err(|_| unexpected())?;
                PullRequestState::Merged {
                    commit: CommitId::Git(oid),
                }
            }
            ViewedState::Closed => PullRequestState::Closed,
        })
    }

    fn enable_auto_merge(&self, pull_request: &PullRequest) -> Result<(), ForgeError> {
        // Without a terminal `gh` needs the method; a merge commit keeps the commits as wf's
        // `local` mode does. A branch with a merge queue ignores it.
        self.run(
            &[
                "pr",
                "merge",
                &pull_request.number.to_string(),
                &format!("--repo={}", self.repository),
                "--auto",
                "--merge",
            ],
            Stdio::piped(),
        )
        .map(drop)
    }
}

fn read_in_background(
    mut pipe: impl Read + Send + 'static,
) -> std::thread::JoinHandle<std::io::Result<String>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })
}

fn joined(reader: std::thread::JoinHandle<std::io::Result<String>>) -> String {
    reader.join().ok().and_then(Result::ok).unwrap_or_default()
}

/// Tells the failures of `gh` apart. Only "not logged in" has an exit code of its own; the rest
/// is told by what `gh` and GitHub write to stderr.
fn failure(
    repository: &RemoteUrl,
    command: String,
    exit_code: Option<i32>,
    stderr: &str,
) -> ForgeError {
    const NOT_LOGGED_IN: &[&str] = &["HTTP 401", "Bad credentials", "gh auth login"];
    const REPOSITORY_UNAVAILABLE: &[&str] = &[
        "Could not resolve to a Repository",
        "HTTP 404",
        "does not have the correct permissions",
        "Resource not accessible",
        "must have push access",
    ];
    const NETWORK: &[&str] = &[
        "error connecting to",
        "dial tcp",
        "i/o timeout",
        "connection refused",
        "connection reset",
        "no such host",
        "TLS handshake timeout",
        "network is unreachable",
    ];
    let says = |phrases: &[&str]| phrases.iter().any(|phrase| stderr.contains(phrase));
    if exit_code == Some(EXIT_NOT_LOGGED_IN) || says(NOT_LOGGED_IN) {
        ForgeError::NotLoggedIn
    } else if says(REPOSITORY_UNAVAILABLE) {
        ForgeError::RepositoryUnavailable {
            repository: repository.to_string(),
            stderr: stderr.to_string(),
        }
    } else if says(NETWORK) {
        ForgeError::Network {
            stderr: stderr.to_string(),
        }
    } else {
        ForgeError::Gh {
            command,
            stderr: stderr.to_string(),
        }
    }
}

/// An entry of `gh pr list --json number,url`.
#[derive(Deserialize)]
struct ListedPullRequest {
    number: u64,
    url: String,
}

/// `gh pr view --json state,mergeable,mergeCommit`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ViewedPullRequest {
    state: ViewedState,
    mergeable: ViewedMergeable,
    merge_commit: Option<ViewedCommit>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ViewedState {
    Open,
    Merged,
    Closed,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ViewedMergeable {
    Mergeable,
    Conflicting,
    Unknown,
}

#[derive(Debug, Deserialize)]
struct ViewedCommit {
    oid: String,
}
