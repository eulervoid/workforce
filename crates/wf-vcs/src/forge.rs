//! The forge that hosts the origin under merge mode `origin`: where wf opens a pull request for an
//! item's branch, reads what became of it and turns on auto-merge. GitHub is the only one, reached
//! through the `gh` CLI.
//!
//! It lives beside git because it is the same boundary: the host of the repository, which wf only
//! reaches by running a program, and which another forge could replace.

use std::time::Duration;

use wf_core::session::CommitId;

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
