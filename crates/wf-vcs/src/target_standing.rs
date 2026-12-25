//! How a target branch of the principal's checkout stands against the same one in wf's bare
//! repository, which agents start from: commits the principal never pushed are invisible to them.
//!
//! The two are compared directly, without a fetch and without writing anything: the checkout's
//! remote-tracking branch of the target may be stale.
//!
//! Whichever side is behind is moved by a fast-forward of the other, and only by one: a push that
//! is never forced, and a fast-forward of the checkout that never touches uncommitted changes.
//! Diverged branches stay as they are, for the principal to rebase.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use wf_core::session::CommitId;

use crate::agent_repository::{ALTERNATE_OBJECTS, read_branch_head};
use crate::bare_repository::target_refspec;
use crate::git::{receive_pack, spawn, spawn_with_input};
use crate::{REMOTE, VcsError};

/// How the checkout's target branch stands against the target in wf's repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetStanding {
    /// Both are at the same commit.
    Same,
    /// The checkout has the branch and wf's repository does not.
    OnlyInCheckout,
    /// The checkout has `commits` that wf's repository lacks, and lacks none of its.
    Ahead { commits: usize },
    /// wf's repository has `commits` that the checkout lacks, as after merges.
    Behind { commits: usize },
    /// Each has commits the other lacks: a push is refused until the checkout is rebased.
    /// `replaced` is the newest commit of the checkout that a rewrite of the target left out: only
    /// the commits after it are the principal's own.
    Diverged { replaced: Option<CommitId> },
}

/// How the branch `target` of the checkout at `checkout` stands against `target` in the bare
/// repository at `bare`. `None` when there is nothing to compare: no bare repository yet, or no
/// branch `target` in the checkout.
///
/// `chain` is every commit the target was at, as the log says. One the target no longer has was
/// rewritten away, where a push that lost was never on the chain.
///
/// Two git calls when both are at the same commit, and four at most unless they diverged: the
/// comparison runs in whichever repository has both commits.
pub fn target_standing(
    checkout: &Path,
    bare: &Path,
    target: &str,
    chain: &BTreeSet<CommitId>,
) -> Result<Option<TargetStanding>, VcsError> {
    if !bare.join("HEAD").is_file() {
        return Ok(None);
    }
    let Some(tip) = branch_tip(checkout, target)? else {
        return Ok(None);
    };
    let Some(target_tip) = branch_tip(bare, target)? else {
        return Ok(Some(TargetStanding::OnlyInCheckout));
    };
    if tip == target_tip {
        return Ok(Some(TargetStanding::Same));
    }
    let diverged = || {
        let replaced = replaced_commit(checkout, bare, &tip, &target_tip, chain)?;
        Ok(Some(TargetStanding::Diverged { replaced }))
    };
    let both = if has_commit(checkout, &target_tip)? {
        checkout
    } else if has_commit(bare, &tip)? {
        bare
    } else {
        return diverged();
    };
    let (ahead, behind) = ahead_and_behind(both, &tip, &target_tip)?;
    Ok(Some(match (ahead, behind) {
        (0, 0) => TargetStanding::Same,
        (commits, 0) => TargetStanding::Ahead { commits },
        (0, commits) => TargetStanding::Behind { commits },
        _ => return diverged(),
    }))
}

/// The newest commit in the history of `tip` that is in that of a commit of `chain` and not in that
/// of `target_tip`.
fn replaced_commit(
    checkout: &Path,
    bare: &Path,
    tip: &str,
    target_tip: &str,
    chain: &BTreeSet<CommitId>,
) -> Result<Option<CommitId>, VcsError> {
    // Neither repository needs to have all of these commits: the checkout may not have fetched
    // the rewrite, and wf's never saw what the principal did not push.
    let objects = bare.join("objects").display().to_string();
    let environment = [(ALTERNATE_OBJECTS, objects.as_str())];
    let commits_without = |left_out: String| {
        let args = ["rev-list", "--topo-order", "--ignore-missing", "--stdin"];
        spawn_with_input(checkout, &environment, args, format!("{tip}\n{left_out}"))?.ok()
    };
    let not_in_target = commits_without(format!("^{target_tip}\n"))?;
    let left_out: String = chain.iter().map(|commit| format!("^{commit}\n")).collect();
    let own = commits_without(format!("^{target_tip}\n{left_out}"))?;
    let own: BTreeSet<&str> = own.lines().collect();
    Ok(not_in_target
        .lines()
        .find(|commit| !own.contains(commit))
        .and_then(|commit| commit.parse().ok())
        .map(CommitId::Git))
}

/// Where the branch `target` points in the checkout and in wf's repository, read from the files of
/// their references without git. The standing of the two changes only when one of them moves, so
/// one taken with the same tips needs no asking [`target_standing`] again. A tip that cannot be
/// read, as of a missing branch or a repository that keeps its references elsewhere, is `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetTips {
    checkout: Option<CommitId>,
    bare: Option<CommitId>,
}

impl TargetTips {
    /// Whether both are known and at the same commit, so that git has nothing to compare.
    pub fn are_same(&self) -> bool {
        self.checkout.is_some() && self.checkout == self.bare
    }

    /// Whether both are known.
    pub fn are_known(&self) -> bool {
        self.checkout.is_some() && self.bare.is_some()
    }
}

/// The [`TargetTips`] of `target` in the checkout at `checkout` and the bare repository at `bare`.
pub fn target_tips(checkout: &Path, bare: &Path, target: &str) -> TargetTips {
    TargetTips {
        checkout: references_directory(checkout)
            .and_then(|directory| read_branch_head(&directory, target)),
        bare: read_branch_head(bare, target),
    }
}

/// The directory with the branches of the checkout at `checkout`, found as git finds it: the first
/// `.git` in `checkout` or a directory above it, as the workforce file may sit below the top of the
/// repository. For a linked worktree, whose `.git` is a file naming its own directory, it is the
/// one it shares with the others.
fn references_directory(checkout: &Path) -> Option<PathBuf> {
    let (top, dot_git, metadata) = checkout.ancestors().find_map(|directory| {
        let dot_git = directory.join(".git");
        let metadata = std::fs::metadata(&dot_git).ok()?;
        Some((directory, dot_git, metadata))
    })?;
    if metadata.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let own = top.join(text.trim().strip_prefix("gitdir:")?.trim());
    match std::fs::read_to_string(own.join("commondir")) {
        Ok(common) => Some(own.join(common.trim())),
        Err(_) => Some(own),
    }
}

/// Pushes the branch `target` of the checkout at `checkout` to the bare repository at `bare`, as
/// `git push wf <target>` does, if that fast-forwards it: a push that does not is refused, never
/// forced. The checkout's remote-tracking branch of the target follows.
pub fn push_target(checkout: &Path, bare: &Path, target: &str) -> Result<(), VcsError> {
    let reference = format!("refs/heads/{target}");
    let refspec = format!("{reference}:{reference}");
    let bare_text = bare.to_string_lossy();
    let receive_pack = receive_pack(bare)?;
    let args = ["push", "--quiet", &receive_pack, &bare_text, &refspec];
    spawn(checkout, &[], args)?.ok()?;
    fetch_tracking_branch(checkout, bare, target)
}

/// Fast-forwards the branch `target` of the checkout at `checkout` to `target` of the bare
/// repository at `bare`, and fails if that is no fast-forward. When the checkout has the branch
/// checked out, its files move with it as `git merge --ff-only` moves them, which refuses to touch
/// uncommitted changes. Otherwise the branch alone moves, unless another worktree of the checkout
/// has it checked out or a rebase or bisect there works on it.
pub fn fast_forward_target(checkout: &Path, bare: &Path, target: &str) -> Result<(), VcsError> {
    fetch_tracking_branch(checkout, bare, target)?;
    let reference = format!("refs/heads/{target}");
    let tracking = format!("refs/remotes/{REMOTE}/{target}");
    let head = spawn(checkout, &[], ["symbolic-ref", "--quiet", "HEAD"])?;
    if head.success && head.stdout.trim() == reference {
        spawn(
            checkout,
            &[],
            ["merge", "--ff-only", "--quiet", "--no-stat", &tracking],
        )?
        .ok()?;
    } else {
        // A fetch into a branch only fast-forwards it, from the tip it read, and refuses a branch
        // that any worktree has checked out or is rebasing or bisecting.
        let refspec = format!("{tracking}:{reference}");
        let args = [
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            ".",
            &refspec,
        ];
        spawn(checkout, &[], args)?.ok()?;
    }
    Ok(())
}

/// Sets the checkout's remote-tracking branch of `target` to where it is in the bare repository,
/// as `git fetch wf <target>` does, and brings its commits along.
fn fetch_tracking_branch(checkout: &Path, bare: &Path, target: &str) -> Result<(), VcsError> {
    let refspec = target_refspec(target);
    let bare_text = bare.to_string_lossy();
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        &bare_text,
        &refspec,
    ];
    spawn(checkout, &[], args)?.ok()?;
    Ok(())
}

/// The commit `branch` points at in the repository at `directory`, if it has the branch.
fn branch_tip(directory: &Path, branch: &str) -> Result<Option<String>, VcsError> {
    let reference = format!("refs/heads/{branch}^{{commit}}");
    let found = spawn(
        directory,
        &[],
        ["rev-parse", "--verify", "--quiet", &reference],
    )?;
    Ok(found.success.then(|| found.stdout.trim().to_string()))
}

/// Whether the repository at `directory` has the commit `commit`.
fn has_commit(directory: &Path, commit: &str) -> Result<bool, VcsError> {
    let object = format!("{commit}^{{commit}}");
    Ok(spawn(directory, &[], ["cat-file", "-e", &object])?.success)
}

/// How many commits `tip` has that `target_tip` lacks, and the other way round.
fn ahead_and_behind(
    directory: &Path,
    tip: &str,
    target_tip: &str,
) -> Result<(usize, usize), VcsError> {
    let range = format!("{tip}...{target_tip}");
    let command = "rev-list --left-right --count";
    let output = spawn(
        directory,
        &[],
        ["rev-list", "--left-right", "--count", &range],
    )?
    .ok()?;
    let mut counts = output.split_whitespace();
    match (counts.next(), counts.next(), counts.next()) {
        (Some(ahead), Some(behind), None) => {
            Ok((parse_count(command, ahead)?, parse_count(command, behind)?))
        }
        _ => Err(VcsError::UnexpectedOutput {
            command: command.into(),
            output,
        }),
    }
}

fn parse_count(command: &str, text: &str) -> Result<usize, VcsError> {
    text.trim().parse().map_err(|_| VcsError::UnexpectedOutput {
        command: command.into(),
        output: text.trim().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GitCli;
    use crate::testing::{TestRepository, configure_failing_hooks, git_in};

    /// A checkout on `main` and wf's bare repository made from it, so both start the same.
    fn checkout_and_bare() -> (TestRepository, std::path::PathBuf) {
        let repo = TestRepository::new();
        let bare = repo.root.path().join("wf-git");
        GitCli::create_bare_repository(&bare, "main", Some(&repo.directory()), crate::Upstream::Wf)
            .unwrap();
        (repo, bare)
    }

    fn standing(repo: &TestRepository, bare: &Path) -> Option<TargetStanding> {
        target_standing(&repo.directory(), bare, "main", &BTreeSet::new()).unwrap()
    }

    /// Commits on `main` in a clone of `bare` and pushes them, as a merge would move the target.
    fn advance_bare(repo: &TestRepository, bare: &Path, commits: usize) {
        let clone = repo.root.path().join("clone");
        if !clone.exists() {
            let (from, to) = (bare.to_str().unwrap(), clone.to_str().unwrap());
            git_in(repo.root.path(), &["clone", "--quiet", from, to]);
            git_in(&clone, &["config", "user.name", "Test"]);
            git_in(&clone, &["config", "user.email", "test@example.com"]);
            git_in(&clone, &["config", "commit.gpgsign", "false"]);
        }
        for index in 0..commits {
            git_in(&clone, &["pull", "--quiet", "--ff-only"]);
            repo.write(&clone, "merged.txt", &format!("{index}\n"));
            repo.commit(&clone, "merged");
            git_in(&clone, &["push", "--quiet", "origin", "main"]);
        }
    }

    fn commit_in_checkout(repo: &TestRepository, name: &str) {
        repo.write(&repo.directory(), name, "local\n");
        repo.commit(&repo.directory(), name);
    }

    fn tips(repo: &TestRepository, bare: &Path) -> TargetTips {
        target_tips(&repo.directory(), bare, "main")
    }

    #[test]
    fn the_tips_move_with_either_side_and_are_read_also_when_packed_from_a_worktree_or_below_the_top()
     {
        let (repo, bare) = checkout_and_bare();
        let checkout = repo.directory();
        let start = tips(&repo, &bare);
        assert_eq!(start.checkout, start.bare);
        assert!(start.checkout.is_some());
        git_in(&checkout, &["pack-refs", "--all"]);
        git_in(&bare, &["pack-refs", "--all"]);
        assert_eq!(tips(&repo, &bare), start);
        commit_in_checkout(&repo, "a.txt");
        let committed = tips(&repo, &bare);
        assert_ne!(committed.checkout, start.checkout);
        assert_eq!(committed.bare, start.bare);
        advance_bare(&repo, &bare, 1);
        let advanced = tips(&repo, &bare);
        assert_eq!(advanced.checkout, committed.checkout);
        assert_ne!(advanced.bare, committed.bare);
        let worktree = repo.root.path().join("worktree");
        git_in(
            &checkout,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "other",
                worktree.to_str().unwrap(),
            ],
        );
        assert_eq!(target_tips(&worktree, &bare, "main"), advanced);
        let below_top = checkout.join("packages").join("app");
        std::fs::create_dir_all(&below_top).unwrap();
        assert_eq!(target_tips(&below_top, &bare, "main"), advanced);
        let worktree_below_top = worktree.join("packages");
        std::fs::create_dir_all(&worktree_below_top).unwrap();
        assert_eq!(target_tips(&worktree_below_top, &bare, "main"), advanced);
        assert_eq!(
            target_tips(&checkout, &bare, "trunk"),
            TargetTips {
                checkout: None,
                bare: None
            }
        );
    }

    #[test]
    fn commits_never_pushed_put_the_checkout_ahead() {
        let (repo, bare) = checkout_and_bare();
        commit_in_checkout(&repo, "a.txt");
        commit_in_checkout(&repo, "b.txt");
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Ahead { commits: 2 })
        );
    }

    #[test]
    fn merges_not_pulled_put_the_checkout_behind_and_commits_on_both_sides_diverge() {
        let (repo, bare) = checkout_and_bare();
        assert_eq!(standing(&repo, &bare), Some(TargetStanding::Same));
        advance_bare(&repo, &bare, 2);
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Behind { commits: 2 }),
            "without a fetch"
        );
        git_in(&repo.directory(), &["fetch", "--quiet", "wf"]);
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Behind { commits: 2 }),
            "counted in the checkout after a fetch"
        );
        advance_bare(&repo, &bare, 1);
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Behind { commits: 3 }),
            "some fetched, one not"
        );
        commit_in_checkout(&repo, "a.txt");
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Diverged { replaced: None })
        );
        git_in(&repo.directory(), &["fetch", "--quiet", "wf"]);
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Diverged { replaced: None }),
            "whichever repository has both"
        );
    }

    #[test]
    fn a_target_that_a_bare_repository_lacks_is_only_in_the_checkout() {
        let repo = TestRepository::new();
        let bare = repo.root.path().join("wf-git");
        GitCli::create_bare_repository(&bare, "main", None, crate::Upstream::Wf).unwrap();
        assert_eq!(standing(&repo, &bare), Some(TargetStanding::OnlyInCheckout));
    }

    #[test]
    fn nothing_compares_without_a_bare_repository_or_a_target_branch() {
        let (repo, bare) = checkout_and_bare();
        assert_eq!(
            target_standing(&repo.directory(), &bare, "trunk", &BTreeSet::new()).unwrap(),
            None
        );
        let missing = repo.root.path().join("no-git");
        assert_eq!(standing(&repo, &missing), None);
    }

    fn push(repo: &TestRepository, bare: &Path) -> Result<(), VcsError> {
        push_target(&repo.directory(), bare, "main")
    }

    fn fast_forward(repo: &TestRepository, bare: &Path) -> Result<(), VcsError> {
        fast_forward_target(&repo.directory(), bare, "main")
    }

    fn tip(directory: &Path, reference: &str) -> String {
        git_in(directory, &["rev-parse", reference])
    }

    #[test]
    fn a_checkout_ahead_is_pushed_and_its_tracking_branch_follows() {
        let (repo, bare) = checkout_and_bare();
        commit_in_checkout(&repo, "a.txt");
        commit_in_checkout(&repo, "b.txt");
        push(&repo, &bare).unwrap();
        assert_eq!(standing(&repo, &bare), Some(TargetStanding::Same));
        let checkout = repo.directory();
        assert_eq!(tip(&bare, "main"), tip(&checkout, "main"));
        assert_eq!(tip(&checkout, "wf/main"), tip(&checkout, "main"));
    }

    #[test]
    fn hooks_in_the_config_that_fail_on_either_side_stop_neither_way() {
        let (repo, bare) = checkout_and_bare();
        let checkout = repo.directory();
        commit_in_checkout(&repo, "a.txt");
        let ahead = tip(&checkout, "main");
        if !configure_failing_hooks(&checkout) || !configure_failing_hooks(&bare) {
            return;
        }
        push(&repo, &bare).unwrap();
        assert_eq!(tip(&bare, "main"), ahead);

        // Back by one, where the checkout is behind and is brought up again.
        for directory in [&checkout, &bare] {
            git_in(directory, &["config", "--remove-section", "hook.failing"]);
            git_in(
                directory,
                &["config", "--remove-section", "hook.also=failing"],
            );
        }
        git_in(&checkout, &["reset", "--quiet", "--hard", "HEAD^"]);
        assert!(configure_failing_hooks(&checkout));
        fast_forward(&repo, &bare).unwrap();
        assert_eq!(tip(&checkout, "main"), ahead);
    }

    #[test]
    fn a_checkout_behind_with_the_target_checked_out_is_fast_forwarded_with_its_files() {
        let (repo, bare) = checkout_and_bare();
        advance_bare(&repo, &bare, 2);
        fast_forward(&repo, &bare).unwrap();
        assert_eq!(standing(&repo, &bare), Some(TargetStanding::Same));
        let checkout = repo.directory();
        assert_eq!(
            std::fs::read_to_string(checkout.join("merged.txt")).unwrap(),
            "1\n"
        );
        assert_eq!(git_in(&checkout, &["status", "--porcelain"]), "");
    }

    #[test]
    fn another_target_moves_both_ways_without_a_change_to_how_the_checkout_is_configured() {
        let (repo, bare) = checkout_and_bare();
        let checkout = repo.directory();
        git_in(&checkout, &["config", "branch.release.remote", "elsewhere"]);
        let config = git_in(&checkout, &["config", "--local", "--list"]);
        git_in(&checkout, &["branch", "--quiet", "release"]);
        let first = tip(&checkout, "release");
        push_target(&checkout, &bare, "release").unwrap();
        assert_eq!(tip(&bare, "release"), first);

        advance_bare(&repo, &bare, 1);
        let second = tip(&bare, "main");
        git_in(&bare, &["branch", "--quiet", "--force", "release", "main"]);
        fast_forward_target(&checkout, &bare, "release").unwrap();
        assert_eq!(tip(&checkout, "release"), second);
        assert_eq!(git_in(&checkout, &["config", "--local", "--list"]), config);
    }

    #[test]
    fn uncommitted_changes_the_fast_forward_would_touch_keep_the_checkout_where_it_is() {
        let (repo, bare) = checkout_and_bare();
        advance_bare(&repo, &bare, 1);
        let checkout = repo.directory();
        repo.write(&checkout, "merged.txt", "mine\n");
        let before = tip(&checkout, "main");
        assert!(fast_forward(&repo, &bare).is_err());
        assert_eq!(tip(&checkout, "main"), before);
        assert_eq!(
            std::fs::read_to_string(checkout.join("merged.txt")).unwrap(),
            "mine\n"
        );
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Behind { commits: 1 })
        );
    }

    #[test]
    fn uncommitted_changes_the_fast_forward_leaves_alone_stay_as_they_are() {
        let (repo, bare) = checkout_and_bare();
        advance_bare(&repo, &bare, 1);
        let checkout = repo.directory();
        repo.write(&checkout, "file.txt", "mine\n");
        fast_forward(&repo, &bare).unwrap();
        assert_eq!(standing(&repo, &bare), Some(TargetStanding::Same));
        assert_eq!(
            std::fs::read_to_string(checkout.join("file.txt")).unwrap(),
            "mine\n"
        );
    }

    #[test]
    fn a_target_not_checked_out_moves_alone() {
        let (repo, bare) = checkout_and_bare();
        advance_bare(&repo, &bare, 1);
        let checkout = repo.directory();
        git_in(&checkout, &["switch", "--quiet", "-c", "own"]);
        repo.write(&checkout, "merged.txt", "mine\n");
        fast_forward(&repo, &bare).unwrap();
        assert_eq!(standing(&repo, &bare), Some(TargetStanding::Same));
        assert_eq!(
            git_in(&checkout, &["symbolic-ref", "--short", "HEAD"]),
            "own"
        );
        assert_eq!(
            std::fs::read_to_string(checkout.join("merged.txt")).unwrap(),
            "mine\n"
        );
    }

    #[test]
    fn a_target_checked_out_in_another_worktree_is_left_alone() {
        let (repo, bare) = checkout_and_bare();
        advance_bare(&repo, &bare, 1);
        let checkout = repo.directory();
        git_in(&checkout, &["switch", "--quiet", "-c", "own"]);
        let other = repo.root.path().join("other");
        git_in(
            &checkout,
            &[
                "worktree",
                "add",
                "--quiet",
                other.to_str().unwrap(),
                "main",
            ],
        );
        assert!(fast_forward(&repo, &bare).is_err());
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Behind { commits: 1 })
        );
    }

    #[test]
    fn diverged_branches_are_neither_pushed_nor_fast_forwarded() {
        let (repo, bare) = checkout_and_bare();
        advance_bare(&repo, &bare, 1);
        commit_in_checkout(&repo, "a.txt");
        let (checkout, bare_tip) = (tip(&repo.directory(), "main"), tip(&bare, "main"));
        assert!(push(&repo, &bare).is_err());
        assert!(fast_forward(&repo, &bare).is_err());
        assert_eq!(tip(&repo.directory(), "main"), checkout);
        assert_eq!(tip(&bare, "main"), bare_tip);
        assert_eq!(
            standing(&repo, &bare),
            Some(TargetStanding::Diverged { replaced: None })
        );

        git_in(&repo.directory(), &["switch", "--quiet", "-c", "own"]);
        assert!(fast_forward(&repo, &bare).is_err(), "nor the branch alone");
        assert_eq!(tip(&repo.directory(), "main"), checkout);
    }
}
