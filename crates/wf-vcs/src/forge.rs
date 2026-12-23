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
use wf_core::lifecycle::{Mergeable, OriginWait, PullRequestState};
use wf_core::policy::{LandingConfig, RemoteUrl};
use wf_core::remedy::Remedy;
use wf_core::session::{CommitId, GitOid};

/// A pull request on the forge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    /// Its number in the repository, which names it to the forge.
    pub number: u64,
    /// Where the principal sees it.
    pub url: String,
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

    /// The latest pull request of `branch`, whatever became of it: how a device that did not
    /// open it finds it.
    fn find(&self, branch: &str) -> Result<Option<PullRequest>, ForgeError>;

    fn state(&self, pull_request: &PullRequest) -> Result<PullRequestState, ForgeError>;

    /// Has the forge merge the pull request as `landing` says once its checks and reviews allow.
    fn enable_auto_merge(
        &self,
        pull_request: &PullRequest,
        landing: LandingConfig,
    ) -> Result<(), ForgeError>;
}

#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("`gh` is not installed or not on PATH; wf reaches GitHub through it")]
    GhMissing,
    #[error("`gh` is not logged in to GitHub")]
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

impl ForgeError {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::GhMissing => Some(Remedy::new("install `gh`")),
            Self::NotLoggedIn => Some(Remedy::run("log in", "gh auth login")),
            Self::RepositoryUnavailable { .. }
            | Self::Network { .. }
            | Self::TimedOut { .. }
            | Self::Spawn(_)
            | Self::Gh { .. }
            | Self::UnexpectedOutput { .. } => None,
        }
    }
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
    /// stored or `GH_TOKEN` gives. The token it prints is never read. Without one, `gh auth token`
    /// fails with "no oauth token found".
    pub fn logged_in(&self) -> Result<(), ForgeError> {
        match self.run(&["auth", "token"], Stdio::null()) {
            Ok(_) => Ok(()),
            Err(ForgeError::Gh { .. }) => Err(ForgeError::NotLoggedIn),
            Err(error) => Err(error),
        }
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

    /// The latest pull request of `branch` in `state` (`open` or `all`), if it has one: `gh`
    /// lists the newest first.
    fn latest_pull_request(
        &self,
        branch: &str,
        state: &str,
    ) -> Result<Option<PullRequest>, ForgeError> {
        let found: Vec<ListedPullRequest> = self.run_json(&[
            "pr",
            "list",
            &format!("--repo={}", self.repository),
            &format!("--head={branch}"),
            &format!("--state={state}"),
            "--limit=1",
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
        if let Some(open) = self.latest_pull_request(branch, "open")? {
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

    fn find(&self, branch: &str) -> Result<Option<PullRequest>, ForgeError> {
        self.latest_pull_request(branch, "all")
    }

    fn state(&self, pull_request: &PullRequest) -> Result<PullRequestState, ForgeError> {
        let args = [
            "pr",
            "view",
            &pull_request.number.to_string(),
            &format!("--repo={}", self.repository),
            "--json=state,mergeable,mergeCommit,mergeStateStatus,reviewDecision,statusCheckRollup,\
             autoMergeRequest",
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
                waits_for: viewed.waits_for(),
                auto_merge: viewed.auto_merge_request.is_some(),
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

    fn enable_auto_merge(
        &self,
        pull_request: &PullRequest,
        landing: LandingConfig,
    ) -> Result<(), ForgeError> {
        // Without a terminal `gh` needs the method. A branch with a merge queue ignores it.
        self.run(
            &[
                "pr",
                "merge",
                &pull_request.number.to_string(),
                &format!("--repo={}", self.repository),
                "--auto",
                merge_method(landing),
            ],
            Stdio::piped(),
        )
        .map(drop)
    }
}

/// The flag of `gh pr merge` for what the target gets.
pub(crate) fn merge_method(landing: LandingConfig) -> &'static str {
    match landing {
        LandingConfig::Merge => "--merge",
        LandingConfig::Commits => "--rebase",
        LandingConfig::Squash => "--squash",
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

/// `gh pr view --json state,mergeable,mergeCommit,mergeStateStatus,reviewDecision,
/// statusCheckRollup,autoMergeRequest`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ViewedPullRequest {
    state: ViewedState,
    mergeable: ViewedMergeable,
    merge_commit: Option<ViewedCommit>,
    #[serde(default)]
    merge_state_status: Option<ViewedMergeState>,
    /// Empty or missing when the target's protection asks for no review.
    #[serde(default)]
    review_decision: Option<String>,
    #[serde(default)]
    status_check_rollup: Vec<ViewedCheck>,
    /// Who turned auto-merge on and how it merges; null while it is off. Only whether it is
    /// there is read.
    #[serde(default)]
    auto_merge_request: Option<serde::de::IgnoredAny>,
}

impl ViewedPullRequest {
    /// What it waits for: a failed check first, then the reviews, then the merge state. Only
    /// whether a check failed is read of the checks, not which or why.
    fn waits_for(&self) -> OriginWait {
        if self.status_check_rollup.iter().any(ViewedCheck::failed) {
            return OriginWait::FailingCheck;
        }
        match self.review_decision.as_deref() {
            Some("CHANGES_REQUESTED") => return OriginWait::ChangesRequested,
            Some("REVIEW_REQUIRED") => return OriginWait::Review,
            _ => {}
        }
        match self.merge_state_status {
            Some(
                ViewedMergeState::Clean | ViewedMergeState::Unstable | ViewedMergeState::HasHooks,
            ) => OriginWait::Merge,
            Some(ViewedMergeState::Behind) => OriginWait::Behind,
            Some(ViewedMergeState::Draft) => OriginWait::Draft,
            Some(ViewedMergeState::Blocked | ViewedMergeState::Other) | None => OriginWait::Origin,
        }
    }
}

/// `mergeStateStatus` of a pull request: what GitHub says of merging it now.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ViewedMergeState {
    Clean,
    /// Mergeable, with a check that did not pass and is not required.
    Unstable,
    HasHooks,
    Behind,
    Draft,
    /// Held by the target's protection: a required review or check.
    Blocked,
    /// `DIRTY` (conflicts, which `mergeable` says), `UNKNOWN`, and what GitHub adds later.
    #[serde(other)]
    Other,
}

/// An entry of `statusCheckRollup`: a check run, which ends with a `conclusion`, or a commit
/// status, which has a `state`.
#[derive(Debug, Deserialize)]
struct ViewedCheck {
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

impl ViewedCheck {
    fn failed(&self) -> bool {
        const FAILED: &[&str] = &[
            "FAILURE",
            "ERROR",
            "TIMED_OUT",
            "CANCELLED",
            "ACTION_REQUIRED",
            "STARTUP_FAILURE",
        ];
        [&self.conclusion, &self.state]
            .into_iter()
            .flatten()
            .any(|said| FAILED.contains(&said.as_str()))
    }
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// `testdata/fake-gh` linked into a directory of its own, where the test puts its answers.
    /// One script for all tests, as macOS checks each new executable for seconds before its first
    /// run.
    struct FakeGh {
        directory: tempfile::TempDir,
    }

    impl FakeGh {
        fn new() -> Self {
            let directory = tempfile::TempDir::new().unwrap();
            let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fake-gh");
            std::os::unix::fs::symlink(script, directory.path().join("gh")).unwrap();
            Self { directory }
        }

        fn answer(&self, subcommand: &str, stdout: &str) {
            self.write(subcommand, "out", stdout);
        }

        fn fail(&self, subcommand: &str, code: i32, stderr: &str) {
            self.write(subcommand, "err", stderr);
            self.write(subcommand, "code", &code.to_string());
        }

        fn write(&self, subcommand: &str, kind: &str, text: &str) {
            let path = self.directory.path().join(format!("{subcommand}.{kind}"));
            std::fs::write(path, text).unwrap();
        }

        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.directory.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn forge(&self) -> GhCli {
            forge_running(&self.directory.path().join("gh"))
        }
    }

    fn forge_running(program: &Path) -> GhCli {
        GhCli {
            program: program.to_path_buf(),
            ..GhCli::new(RemoteUrl::new("git@github.com:owner/repo.git").unwrap())
        }
    }

    fn pull_request(number: u64) -> PullRequest {
        PullRequest {
            number,
            url: format!("https://github.com/owner/repo/pull/{number}"),
        }
    }

    fn view(json: &str) -> Result<PullRequestState, ForgeError> {
        let gh = FakeGh::new();
        gh.answer("pr-view", json);
        gh.forge().state(&pull_request(12))
    }

    #[test]
    fn a_branch_without_a_pull_request_gets_one_into_the_target() {
        let gh = FakeGh::new();
        gh.answer("pr-list", "[]\n");
        gh.answer("pr-create", "https://github.com/owner/repo/pull/12\n");
        let opened = gh
            .forge()
            .open("wf/abc", "main", "Parse the config", "- [x] parse")
            .unwrap();
        assert_eq!(opened, pull_request(12));
        let create = gh
            .calls()
            .into_iter()
            .find(|call| call.starts_with("pr create"))
            .unwrap();
        assert_eq!(
            create,
            "pr create --repo=git@github.com:owner/repo.git --head=wf/abc --base=main \
             --title=Parse the config --body=- [x] parse"
        );
    }

    #[test]
    fn a_branch_with_an_open_pull_request_gets_that_one_back() {
        let gh = FakeGh::new();
        gh.answer(
            "pr-list",
            r#"[{"number":7,"url":"https://github.com/owner/repo/pull/7"}]"#,
        );
        let opened = gh.forge().open("wf/abc", "main", "Title", "Body").unwrap();
        assert_eq!(opened, pull_request(7));
        assert!(
            gh.calls().iter().all(|call| !call.starts_with("pr create")),
            "{:?}",
            gh.calls()
        );
    }

    #[test]
    fn the_latest_pull_request_of_a_branch_is_found_whatever_became_of_it() {
        let gh = FakeGh::new();
        gh.answer(
            "pr-list",
            r#"[{"number":9,"url":"https://github.com/owner/repo/pull/9"}]"#,
        );
        assert_eq!(gh.forge().find("wf/abc").unwrap(), Some(pull_request(9)));
        assert_eq!(
            gh.calls(),
            [
                "pr list --repo=git@github.com:owner/repo.git --head=wf/abc --state=all --limit=1 \
              --json=number,url"
            ]
        );

        let none = FakeGh::new();
        none.answer("pr-list", "[]\n");
        assert_eq!(none.forge().find("wf/abc").unwrap(), None);
    }

    #[test]
    fn an_open_pull_request_says_whether_it_merges() {
        for (mergeable, expected) in [
            ("MERGEABLE", Mergeable::Yes),
            ("CONFLICTING", Mergeable::Conflicting),
            ("UNKNOWN", Mergeable::Unknown),
        ] {
            let state = view(&format!(
                r#"{{"mergeCommit":null,"mergeable":"{mergeable}","state":"OPEN"}}"#
            ))
            .unwrap();
            assert_eq!(
                state,
                PullRequestState::Open {
                    mergeable: expected,
                    waits_for: OriginWait::Origin,
                    auto_merge: false,
                }
            );
        }
    }

    #[test]
    fn an_open_pull_request_says_whether_auto_merge_is_on() {
        for (request, expected) in [
            ("null", false),
            (
                r#"{"mergeMethod":"MERGE","enabledBy":{"login":"ada"}}"#,
                true,
            ),
        ] {
            let state = view(&format!(
                r#"{{"mergeCommit":null,"mergeable":"MERGEABLE","state":"OPEN",
                    "autoMergeRequest":{request}}}"#
            ))
            .unwrap();
            assert!(
                matches!(state, PullRequestState::Open { auto_merge, .. } if auto_merge == expected),
                "{request}: {state:?}"
            );
        }
    }

    #[test]
    fn an_open_pull_request_says_what_it_waits_for() {
        let failed_check = r#"[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"FAILURE"},
            {"__typename":"StatusContext","state":"SUCCESS"}]"#;
        let failed_status = r#"[{"__typename":"StatusContext","state":"ERROR"}]"#;
        let running = r#"[{"__typename":"CheckRun","status":"IN_PROGRESS","conclusion":""}]"#;
        for (merge_state, review, checks, expected) in [
            (
                "BLOCKED",
                "REVIEW_REQUIRED",
                failed_check,
                OriginWait::FailingCheck,
            ),
            ("BLOCKED", "", failed_status, OriginWait::FailingCheck),
            (
                "BLOCKED",
                "CHANGES_REQUESTED",
                running,
                OriginWait::ChangesRequested,
            ),
            ("BLOCKED", "REVIEW_REQUIRED", running, OriginWait::Review),
            ("BLOCKED", "APPROVED", running, OriginWait::Origin),
            ("CLEAN", "APPROVED", "[]", OriginWait::Merge),
            ("UNSTABLE", "", "[]", OriginWait::Merge),
            ("BEHIND", "", "[]", OriginWait::Behind),
            ("DRAFT", "", "[]", OriginWait::Draft),
            ("UNKNOWN", "", "[]", OriginWait::Origin),
            ("SOMETHING_NEW", "", "[]", OriginWait::Origin),
        ] {
            let state = view(&format!(
                r#"{{"mergeCommit":null,"mergeable":"MERGEABLE","state":"OPEN",
                    "mergeStateStatus":"{merge_state}","reviewDecision":"{review}",
                    "statusCheckRollup":{checks}}}"#
            ))
            .unwrap();
            assert_eq!(
                state,
                PullRequestState::Open {
                    mergeable: Mergeable::Yes,
                    waits_for: expected,
                    auto_merge: false,
                },
                "{merge_state}, {review}, {checks}"
            );
        }
    }

    #[test]
    fn a_merged_pull_request_has_the_commit_it_merged_as() {
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let state = view(&format!(
            r#"{{"mergeCommit":{{"oid":"{oid}"}},"mergeable":"UNKNOWN","state":"MERGED"}}"#
        ))
        .unwrap();
        assert_eq!(
            state,
            PullRequestState::Merged {
                commit: CommitId::Git(oid.parse().unwrap())
            }
        );
    }

    #[test]
    fn a_pull_request_closed_without_merging_is_closed() {
        let state =
            view(r#"{"mergeCommit":null,"mergeable":"MERGEABLE","state":"CLOSED"}"#).unwrap();
        assert_eq!(state, PullRequestState::Closed);
    }

    #[test]
    fn a_merged_pull_request_without_a_commit_is_unexpected() {
        let error = view(r#"{"mergeCommit":null,"mergeable":"UNKNOWN","state":"MERGED"}"#);
        assert!(
            matches!(error, Err(ForgeError::UnexpectedOutput { .. })),
            "{error:?}"
        );
    }

    #[test]
    fn auto_merge_is_turned_on_for_the_pull_request_with_the_method_of_the_landing() {
        for (landing, method) in [
            (LandingConfig::Merge, "--merge"),
            (LandingConfig::Commits, "--rebase"),
            (LandingConfig::Squash, "--squash"),
        ] {
            let gh = FakeGh::new();
            gh.forge()
                .enable_auto_merge(&pull_request(12), landing)
                .unwrap();
            assert_eq!(
                gh.calls(),
                [format!(
                    "pr merge 12 --repo=git@github.com:owner/repo.git --auto {method}"
                )]
            );
        }
    }

    #[test]
    fn without_gh_the_forge_says_it_is_missing() {
        let directory = tempfile::TempDir::new().unwrap();
        let forge = forge_running(&directory.path().join("gh"));
        assert!(matches!(forge.logged_in(), Err(ForgeError::GhMissing)));
        assert!(matches!(
            forge.state(&pull_request(1)),
            Err(ForgeError::GhMissing)
        ));
    }

    /// What `gh` 2.103 wrote for each failure, and what it becomes.
    #[test]
    fn the_failures_of_gh_are_kept_apart() {
        /// Whether the error is the one the failure should become.
        type Expected = fn(&ForgeError) -> bool;
        let cases: [(i32, &str, Expected); 7] = [
            (
                4,
                "To get started with GitHub CLI, please run:  gh auth login\n\
                 Alternatively, populate the GH_TOKEN environment variable with a GitHub API \
                 authentication token.",
                |error| matches!(error, ForgeError::NotLoggedIn),
            ),
            (
                1,
                "HTTP 401: Bad credentials (https://api.github.com/graphql)\n\
                 Try authenticating with:  gh auth login -h github.com",
                |error| matches!(error, ForgeError::NotLoggedIn),
            ),
            (
                1,
                "GraphQL: Could not resolve to a Repository with the name 'owner/repo'. \
                 (repository)",
                |error| matches!(error, ForgeError::RepositoryUnavailable { .. }),
            ),
            (
                1,
                "pull request create failed: GraphQL: ada does not have the correct permissions \
                 to execute `CreatePullRequest` (createPullRequest)",
                |error| matches!(error, ForgeError::RepositoryUnavailable { .. }),
            ),
            (
                1,
                "error connecting to api.github.com\n\
                 check your internet connection or https://githubstatus.com",
                |error| matches!(error, ForgeError::Network { .. }),
            ),
            (
                1,
                "Post \"https://api.github.com/graphql\": dial tcp 140.82.121.6:443: connect: \
                 connection refused",
                |error| matches!(error, ForgeError::Network { .. }),
            ),
            (
                1,
                "GraphQL: Pull request Auto merge is not allowed for this repository \
                 (enablePullRequestAutoMerge)",
                |error| {
                    matches!(error, ForgeError::Gh { command, stderr }
                        if command.starts_with("pr merge")
                            && stderr.contains("Auto merge is not allowed"))
                },
            ),
        ];
        for (code, stderr, expected) in cases {
            let gh = FakeGh::new();
            gh.fail("pr-merge", code, stderr);
            let error = gh
                .forge()
                .enable_auto_merge(&pull_request(12), LandingConfig::Merge)
                .unwrap_err();
            assert!(expected(&error), "{stderr}: {error:?}");
        }
    }

    #[test]
    fn logged_in_is_what_gh_auth_token_says() {
        let gh = FakeGh::new();
        gh.answer("auth-token", "gho_secret\n");
        gh.forge().logged_in().unwrap();
        gh.fail("auth-token", 1, "no oauth token found for github.com");
        assert!(matches!(
            gh.forge().logged_in(),
            Err(ForgeError::NotLoggedIn)
        ));
    }

    #[test]
    fn a_gh_that_hangs_is_stopped_at_the_timeout() {
        let gh = FakeGh::new();
        gh.write("pr-view", "sleep", "120");
        let forge = GhCli {
            timeout: Duration::from_millis(200),
            ..gh.forge()
        };
        let error = forge.state(&pull_request(12)).unwrap_err();
        assert!(matches!(error, ForgeError::TimedOut { .. }), "{error:?}");
    }

    #[test]
    fn output_that_is_not_the_json_asked_for_is_unexpected() {
        let error = view("Showing pull request #12").unwrap_err();
        assert!(
            matches!(error, ForgeError::UnexpectedOutput { .. }),
            "{error:?}"
        );
    }
}
