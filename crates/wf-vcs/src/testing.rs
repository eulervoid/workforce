//! A git repository for tests, shared by the crates that run against one (feature `testing`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use wf_core::lifecycle::{Mergeable, OriginWait, PullRequestState};
use wf_core::policy::LandingConfig;
use wf_core::session::{CommitId, GitOid};

use crate::{Forge, ForgeError, GitCli, PullRequest};

/// The global git config of the tests.
const GLOBAL_CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/testing.gitconfig");

/// Has git in this process, and in what it spawns, ignore the git config of the machine and the
/// identity a session gives its agent, so that a test passes or fails alike on every machine. It
/// leaves git without an identity: a repository gets one from [`set_identity`].
///
/// The helpers here call it; a fixture that starts a daemon before it uses one calls it first.
pub fn ignore_machine_config() {
    static IGNORED: std::sync::Once = std::sync::Once::new();
    IGNORED.call_once(|| {
        // SAFETY: runs once, before the test that called it starts anything. Tests on other threads
        // read and spawn through std, which locks the environment.
        unsafe {
            std::env::set_var(crate::config::GLOBAL_CONFIG_VARIABLE, GLOBAL_CONFIG);
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            for variable in [
                crate::CONFIG_COUNT,
                "GIT_AUTHOR_NAME",
                "GIT_AUTHOR_EMAIL",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
            ] {
                std::env::remove_var(variable);
            }
        }
    });
}

/// Gives `repository` the identity its commits and merges are made with.
pub fn set_identity(repository: &Path) {
    git_in(repository, &["config", "user.name", "Test"]);
    git_in(repository, &["config", "user.email", "test@example.com"]);
}

/// Runs `git` in `directory`, which must succeed, and returns its trimmed standard output.
pub fn git_in(directory: &Path, args: &[&str]) -> String {
    ignore_machine_config();
    let output = Command::new("git")
        .args(args)
        .current_dir(directory)
        .env_remove("GIT_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// Sets hooks that fail in the config of `repository`, for every event, so that a git that runs
/// them can no longer move a reference there. Returns `false`, and says so, when the git here does
/// not know hooks in the config: the test that needs them is then to be skipped.
#[cfg(test)]
pub(crate) fn configure_failing_hooks(repository: &Path) -> bool {
    // A name may hold a `=`, which `git -c` cannot express.
    for name in ["failing", "also=failing"] {
        for event in crate::git::HOOK_EVENTS {
            let key = format!("hook.{name}.event");
            git_in(repository, &["config", "--add", &key, event]);
        }
        let key = format!("hook.{name}.command");
        git_in(repository, &["config", &key, "false"]);
    }
    let moved = Command::new("git")
        .args(["update-ref", "refs/test/hooked", "HEAD"])
        .current_dir(repository)
        .env_remove("GIT_DIR")
        .output()
        .unwrap();
    if moved.status.success() {
        eprintln!("skipped: this git does not know hooks in the config");
        return false;
    }
    let refusal = String::from_utf8_lossy(&moved.stderr);
    assert!(refusal.contains("reference-transaction"), "{refusal}");
    true
}

/// Makes `directory` a repository on `main` with one commit that has `file.txt` of three lines.
pub fn init_repository(directory: &Path) {
    git_in(directory, &["init", "--quiet", "--initial-branch=main"]);
    set_identity(directory);
    std::fs::write(directory.join("file.txt"), "one\ntwo\nthree\n").unwrap();
    git_in(directory, &["add", "--all"]);
    git_in(directory, &["commit", "--quiet", "-m", "first"]);
}

/// A bare copy of `repository`'s branches beside it, standing in for the origin of merge mode
/// `origin`; returns its path.
pub fn origin_of(repository: &TestRepository) -> PathBuf {
    let path = repository.root.path().join("origin.git");
    let (source, target) = (repository.directory(), path.display().to_string());
    git_in(
        repository.root.path(),
        &[
            "clone",
            "--quiet",
            "--bare",
            &source.display().to_string(),
            &target,
        ],
    );
    path
}

/// A repository on `main` with one commit that has `file.txt`, in a temporary directory that
/// also has room for worktrees.
pub struct TestRepository {
    pub root: tempfile::TempDir,
    pub git: GitCli,
}

impl Default for TestRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl TestRepository {
    pub fn new() -> Self {
        let root = tempfile::TempDir::new().unwrap();
        let repository = root.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        init_repository(&repository);
        Self {
            git: GitCli::open(&repository).unwrap(),
            root,
        }
    }

    /// The main checkout.
    pub fn directory(&self) -> PathBuf {
        self.git.repository().to_path_buf()
    }

    pub fn write(&self, directory: &Path, name: &str, text: &str) {
        std::fs::write(directory.join(name), text).unwrap();
    }

    /// Commits everything in `directory`.
    pub fn commit(&self, directory: &Path, message: &str) -> CommitId {
        git_in(directory, &["add", "--all"]);
        git_in(directory, &["commit", "--quiet", "-m", message]);
        self.commit_id("HEAD", directory)
    }

    /// Where the worktree called `name` goes, outside the repository.
    pub fn worktree_path(&self, name: &str) -> PathBuf {
        self.root.path().join("worktrees").join(name)
    }

    /// Checks `branch` out in a linked worktree at `path`, made at the tip of `target` if the
    /// branch does not exist yet.
    pub fn prepare_worktree(&self, branch: &str, path: &Path, target: &str) {
        let exists = Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .current_dir(self.directory())
            .env_remove("GIT_DIR")
            .output()
            .unwrap()
            .status
            .success();
        let path = path.to_str().unwrap();
        let start = format!("refs/heads/{target}");
        let args: Vec<&str> = if exists {
            vec!["worktree", "add", "--quiet", path, branch]
        } else {
            vec!["worktree", "add", "--quiet", "-b", branch, path, &start]
        };
        git_in(&self.directory(), &args);
    }

    /// Removes the linked worktree at `path` with whatever is uncommitted in it.
    pub fn remove_worktree(&self, path: &Path) {
        git_in(
            &self.directory(),
            &["worktree", "remove", "--force", path.to_str().unwrap()],
        );
    }

    /// Work on `branch` in its worktree and return the commit.
    pub fn work(&self, branch: &str, name: &str, text: &str) -> CommitId {
        let path = self.worktree_path(branch);
        self.prepare_worktree(branch, &path, "main");
        self.write(&path, name, text);
        self.commit(&path, &format!("change {name}"))
    }

    pub fn main(&self) -> CommitId {
        self.git.branch_head("main").unwrap()
    }

    /// The commit `revision` names in `directory`.
    pub fn commit_id(&self, revision: &str, directory: &Path) -> CommitId {
        let oid: GitOid = git_in(directory, &["rev-parse", revision]).parse().unwrap();
        CommitId::Git(oid)
    }

    /// Has the repository's config sign commits, with a stand-in for ssh-keygen that writes
    /// a signature beside the data it gets.
    pub fn sign_with_a_fake_signer(&self) {
        let signer = self.root.path().join("fake-sign");
        std::fs::write(
            &signer,
            "#!/bin/sh\nfor last; do :; done\necho 'fake signature' > \"$last.sig\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&signer, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        for (key, value) in [
            ("commit.gpgsign", "true"),
            ("gpg.format", "ssh"),
            ("user.signingkey", "key::ssh-ed25519 AAAAfake"),
            ("gpg.ssh.program", signer.to_str().unwrap()),
        ] {
            git_in(&self.directory(), &["config", key, value]);
        }
    }

    pub fn parents(&self, commit: CommitId) -> Vec<String> {
        let line = git_in(
            &self.directory(),
            &["rev-list", "--parents", "-n", "1", &commit.to_string()],
        );
        line.split_whitespace()
            .skip(1)
            .map(str::to_string)
            .collect()
    }
}

/// A forge in memory, for the tests of the crates that open pull requests. A pull request opens
/// mergeable; the test moves it on with [`FakeForge::set_state`].
#[derive(Debug, Default)]
pub struct FakeForge {
    pull_requests: Mutex<Vec<OpenedPullRequest>>,
    /// Whether it answers as a forge that cannot be reached.
    unreachable: AtomicBool,
    /// What it says when it refuses to turn on auto-merge, while it does.
    refuses_auto_merge: Mutex<Option<String>>,
}

/// A pull request [`FakeForge`] opened, with what it was opened with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedPullRequest {
    pub pull_request: PullRequest,
    pub branch: String,
    pub target: String,
    pub title: String,
    pub body: String,
    pub state: PullRequestState,
    pub auto_merge: bool,
}

impl FakeForge {
    /// Every pull request opened so far, oldest first.
    pub fn pull_requests(&self) -> Vec<OpenedPullRequest> {
        self.pull_requests.lock().unwrap().clone()
    }

    pub fn set_state(&self, pull_request: &PullRequest, state: PullRequestState) {
        self.with(pull_request, |opened| opened.state = state);
    }

    /// From now on it refuses to turn on auto-merge, saying `why`, or turns it on again.
    pub fn refuse_auto_merge(&self, why: Option<&str>) {
        *self.refuses_auto_merge.lock().unwrap() = why.map(str::to_string);
    }

    /// From now on it fails as a forge that cannot be reached, or answers again.
    pub fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::SeqCst);
    }

    fn reach(&self) -> Result<(), ForgeError> {
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(ForgeError::Network {
                stderr: "dial tcp: i/o timeout".to_string(),
            });
        }
        Ok(())
    }

    fn with<T>(
        &self,
        pull_request: &PullRequest,
        change: impl FnOnce(&mut OpenedPullRequest) -> T,
    ) -> T {
        let mut pull_requests = self.pull_requests.lock().unwrap();
        let opened = pull_requests
            .iter_mut()
            .find(|opened| opened.pull_request == *pull_request)
            .expect("the fake forge opened this pull request");
        change(opened)
    }
}

impl Forge for FakeForge {
    fn open(
        &self,
        branch: &str,
        target: &str,
        title: &str,
        body: &str,
    ) -> Result<PullRequest, ForgeError> {
        self.reach()?;
        let mut pull_requests = self.pull_requests.lock().unwrap();
        let open = pull_requests.iter().find(|opened| {
            opened.branch == branch && matches!(opened.state, PullRequestState::Open { .. })
        });
        if let Some(open) = open {
            return Ok(open.pull_request.clone());
        }
        let number = pull_requests.len() as u64 + 1;
        let pull_request = PullRequest {
            number,
            url: format!("https://github.com/owner/repo/pull/{number}"),
        };
        pull_requests.push(OpenedPullRequest {
            pull_request: pull_request.clone(),
            branch: branch.to_string(),
            target: target.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            state: PullRequestState::Open {
                mergeable: Mergeable::Yes,
                waits_for: OriginWait::Origin,
                auto_merge: false,
            },
            auto_merge: false,
        });
        Ok(pull_request)
    }

    fn find(&self, branch: &str) -> Result<Option<PullRequest>, ForgeError> {
        self.reach()?;
        let pull_requests = self.pull_requests.lock().unwrap();
        Ok(pull_requests
            .iter()
            .rfind(|opened| opened.branch == branch)
            .map(|opened| opened.pull_request.clone()))
    }

    /// Its state, with auto-merge on once it was turned on.
    fn state(&self, pull_request: &PullRequest) -> Result<PullRequestState, ForgeError> {
        self.reach()?;
        Ok(self.with(pull_request, |opened| {
            let mut state = opened.state.clone();
            if let PullRequestState::Open { auto_merge, .. } = &mut state {
                *auto_merge = opened.auto_merge;
            }
            state
        }))
    }

    fn enable_auto_merge(
        &self,
        pull_request: &PullRequest,
        landing: LandingConfig,
    ) -> Result<(), ForgeError> {
        self.reach()?;
        if let Some(why) = self.refuses_auto_merge.lock().unwrap().clone() {
            return Err(ForgeError::Gh {
                command: format!(
                    "pr merge {} --auto {}",
                    pull_request.number,
                    crate::forge::merge_method(landing)
                ),
                stderr: why,
            });
        }
        self.with(pull_request, |opened| opened.auto_merge = true);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_without_an_identity_cannot_be_committed_in_on_any_machine() {
        ignore_machine_config();
        let directory = tempfile::TempDir::new().unwrap();
        git_in(directory.path(), &["init", "--quiet"]);
        let commit = || {
            Command::new("git")
                .args(["commit", "--quiet", "--allow-empty", "-m", "first"])
                .current_dir(directory.path())
                .output()
                .unwrap()
        };

        let refused = commit();
        assert!(!refused.status.success());
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(said.contains("identity unknown"), "{said}");

        set_identity(directory.path());
        assert!(commit().status.success());
    }
}
