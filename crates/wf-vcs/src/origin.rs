//! The origin of merge mode `origin` (SPEC §10): the repository the policy names, which decides
//! the merge. `<wf>/git` has it as its remote `origin`, pushes item branches to it and fetches its
//! target. Git runs as it does everywhere else, without hooks or a prompt; the credentials are the
//! machine's (an ssh agent, a credential helper).
//!
//! What this repository last fetched or pushed of a branch of the origin stays under
//! `refs/remotes/origin/`, apart from its own branches.

use wf_core::session::CommitId;

use crate::VcsError;
use crate::git::GitCli;

/// The name of the remote `<wf>/git` has for the origin.
pub const ORIGIN: &str = "origin";

/// What a push of a branch to the origin did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginPush {
    /// The origin's branch is at `commit` now.
    Pushed { commit: CommitId },
    /// The origin's branch is not where this repository last pushed it, so someone else moved it,
    /// and the push did not overwrite it.
    Rejected,
}

/// Where this repository keeps what it last saw of `branch` of the origin.
fn tracking_ref(branch: &str) -> String {
    format!("refs/remotes/{ORIGIN}/{branch}")
}

impl GitCli {
    /// Makes `url` the remote `origin`, unless it is already.
    pub fn set_origin(&self, url: &str) -> Result<(), VcsError> {
        let key = format!("remote.{ORIGIN}.url");
        let known = self.run(self.repository(), &[], ["config", "--get", &key])?;
        if known.success && known.stdout.trim_end_matches('\n') == url {
            return Ok(());
        }
        self.run(self.repository(), &[], ["config", &key, url])?
            .ok()?;
        Ok(())
    }

    /// Fetches `branch` of the origin, such as the target, and returns where it is, `None` when
    /// the origin has no such branch. Forced, so that a rewrite of the origin is seen as one
    /// rather than refused.
    pub fn fetch_origin_branch(&self, branch: &str) -> Result<Option<CommitId>, VcsError> {
        let tracking = tracking_ref(branch);
        let refspec = format!("+refs/heads/{branch}:{tracking}");
        let fetched = self.run(
            self.repository(),
            &[],
            [
                "-c",
                "fetch.fsckObjects=true",
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                ORIGIN,
                &refspec,
            ],
        )?;
        if !fetched.success {
            if fetched.stderr.contains("couldn't find remote ref") {
                return Ok(None);
            }
            return Err(fetched.origin_error());
        }
        self.origin_branch(branch)
    }

    /// Whether the repository at `url` has the branch `branch`, asked of it without fetching
    /// anything.
    pub fn has_branch_at(&self, url: &str, branch: &str) -> Result<bool, VcsError> {
        let reference = format!("refs/heads/{branch}");
        let listed = self.run(
            self.repository(),
            &[],
            ["ls-remote", "--quiet", "--heads", "--", url, &reference],
        )?;
        if !listed.success {
            return Err(listed.origin_error());
        }
        // The pattern also matches a branch whose name ends in it.
        Ok(listed
            .stdout
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(&reference)))
    }

    /// Where `branch` of the origin was when this repository last fetched or pushed it.
    pub fn origin_branch(&self, branch: &str) -> Result<Option<CommitId>, VcsError> {
        self.find_commit(&tracking_ref(branch))
    }

    /// Pushes `commit` to `branch` of the origin, over what this repository last pushed or
    /// fetched there and nothing else (`--force-with-lease`): a later submission rebases the
    /// branch, and a branch someone else moved at the origin is left as it is.
    pub fn push_to_origin(&self, branch: &str, commit: CommitId) -> Result<OriginPush, VcsError> {
        let tracking = tracking_ref(branch);
        let expected = self
            .find_commit(&tracking)?
            .map_or_else(String::new, |last| last.to_string());
        let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
        let refspec = format!("{commit}:refs/heads/{branch}");
        let pushed = self.run(
            self.repository(),
            &[],
            ["push", "--porcelain", &lease, ORIGIN, &refspec],
        )?;
        if !pushed.success {
            // `--porcelain` marks each refused reference with `!`; without one the origin was not
            // reached.
            if pushed.stdout.lines().any(|line| line.starts_with('!')) {
                return Ok(OriginPush::Rejected);
            }
            return Err(pushed.origin_error());
        }
        let commit_text = commit.to_string();
        self.run(
            self.repository(),
            &[],
            ["update-ref", &tracking, &commit_text],
        )?
        .ok()?;
        Ok(OriginPush::Pushed { commit })
    }

    /// Deletes `branch` at the origin, and what this repository knows of it. A branch the origin
    /// no longer has, as one GitHub deleted after its pull request merged, is no error.
    pub fn delete_origin_branch(&self, branch: &str) -> Result<(), VcsError> {
        let refspec = format!(":refs/heads/{branch}");
        let deleted = self.run(
            self.repository(),
            &[],
            ["push", "--porcelain", ORIGIN, &refspec],
        )?;
        if !deleted.success && !deleted.stderr.contains("remote ref does not exist") {
            return Err(deleted.origin_error());
        }
        let tracking = tracking_ref(branch);
        self.run(self.repository(), &[], ["update-ref", "-d", &tracking])?
            .ok()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::testing::{TestRepository, git_in, origin_of};

    /// A repository standing in for `<wf>/git`, with `origin` as its origin, and the principal's
    /// checkout that the origin was made from.
    struct Scene {
        checkout: TestRepository,
        origin: PathBuf,
        wf: GitCli,
    }

    impl Scene {
        fn new() -> Self {
            let checkout = TestRepository::new();
            let origin = origin_of(&checkout);
            let path = checkout.root.path().join("wf-git");
            let wf = GitCli::create_bare_repository(
                &path,
                "main",
                Some(&checkout.directory()),
                crate::Upstream::Wf,
            )
            .unwrap();
            wf.set_origin(&origin.display().to_string()).unwrap();
            Self {
                checkout,
                origin,
                wf,
            }
        }

        fn wf_path(&self) -> &Path {
            self.wf.repository()
        }

        /// A commit on `branch` of the checkout, pushed to `<wf>/git` as `branch`.
        fn branch(&self, branch: &str, file: &str) -> CommitId {
            let commit = self.checkout.work(branch, file, "x\n");
            let source = self.checkout.directory().display().to_string();
            let refspec = format!("+refs/heads/{branch}:refs/heads/{branch}");
            git_in(self.wf_path(), &["fetch", "--quiet", &source, &refspec]);
            commit
        }

        /// `branch` of the origin moved to `revision` of the checkout, by someone else.
        fn move_origin(&self, revision: &str, branch: &str) {
            let refspec = format!("+{revision}:refs/heads/{branch}");
            git_in(
                &self.checkout.directory(),
                &[
                    "push",
                    "--quiet",
                    &self.origin.display().to_string(),
                    &refspec,
                ],
            );
        }

        fn at_origin(&self, branch: &str) -> CommitId {
            let reference = format!("refs/heads/{branch}");
            CommitId::Git(
                git_in(&self.origin, &["rev-parse", &reference])
                    .parse()
                    .unwrap(),
            )
        }
    }

    #[test]
    fn the_origin_is_set_once_and_changes_with_the_policy() {
        let scene = Scene::new();
        let origin = scene.origin.display().to_string();
        scene.wf.set_origin(&origin).unwrap();
        assert_eq!(git_in(scene.wf_path(), &["remote"]), "origin");
        scene
            .wf
            .set_origin("git@example.com:owner/repo.git")
            .unwrap();
        assert_eq!(
            git_in(scene.wf_path(), &["remote", "get-url", "origin"]),
            "git@example.com:owner/repo.git"
        );
    }

    #[test]
    fn the_target_of_the_origin_is_fetched_forward_and_rewritten() {
        let scene = Scene::new();
        let main = scene.checkout.main();
        assert_eq!(scene.wf.fetch_origin_branch("main").unwrap(), Some(main));

        let ahead = scene.checkout.work("ahead", "ahead.txt", "x\n");
        scene.move_origin("ahead", "main");
        assert_eq!(scene.wf.fetch_origin_branch("main").unwrap(), Some(ahead));
        assert_eq!(scene.wf.origin_branch("main").unwrap(), Some(ahead));
        assert_eq!(
            scene.wf.branch_head("main").unwrap(),
            main,
            "the target of wf's repository is not moved"
        );

        let rewritten = scene.checkout.work("rewritten", "rewritten.txt", "x\n");
        scene.move_origin("rewritten", "main");
        assert_eq!(
            scene.wf.fetch_origin_branch("main").unwrap(),
            Some(rewritten)
        );
    }

    #[test]
    fn an_origin_without_the_target_has_nothing_to_fetch() {
        let scene = Scene::new();
        assert_eq!(scene.wf.fetch_origin_branch("trunk").unwrap(), None);
        assert_eq!(scene.wf.origin_branch("trunk").unwrap(), None);
    }

    #[test]
    fn the_origin_is_asked_for_a_branch_without_fetching_it() {
        let scene = Scene::new();
        scene.move_origin("main", "release");
        scene.move_origin("main", "old/refs/heads/next");
        let url = scene.origin.display().to_string();
        assert!(scene.wf.has_branch_at(&url, "release").unwrap());
        assert!(!scene.wf.has_branch_at(&url, "next").unwrap());
        assert_eq!(scene.wf.origin_branch("release").unwrap(), None);
        let gone = scene.checkout.root.path().join("gone.git");
        assert!(matches!(
            scene
                .wf
                .has_branch_at(&gone.display().to_string(), "release"),
            Err(VcsError::Origin { .. })
        ));
    }

    #[test]
    fn an_origin_that_cannot_be_reached_is_an_origin_error() {
        let scene = Scene::new();
        let gone = scene.checkout.root.path().join("gone.git");
        scene.wf.set_origin(&gone.display().to_string()).unwrap();
        assert!(matches!(
            scene.wf.fetch_origin_branch("main"),
            Err(VcsError::Origin { .. })
        ));
        let item = scene.branch("wf/item", "item.txt");
        assert!(matches!(
            scene.wf.push_to_origin("wf/item", item),
            Err(VcsError::Origin { .. })
        ));
    }

    #[test]
    fn an_item_branch_is_pushed_and_pushed_again_over_its_own_last_push_once_rebased() {
        let scene = Scene::new();
        let first = scene.branch("wf/item", "item.txt");
        assert_eq!(
            scene.wf.push_to_origin("wf/item", first).unwrap(),
            OriginPush::Pushed { commit: first }
        );
        assert_eq!(scene.at_origin("wf/item"), first);

        // Rebased onto a target that moved: not a fast-forward of what was pushed.
        let checkout = scene.checkout.directory();
        scene.checkout.write(&checkout, "main.txt", "x\n");
        scene.checkout.commit(&checkout, "main");
        let worktree = scene.checkout.worktree_path("wf/item");
        git_in(&worktree, &["rebase", "--quiet", "main"]);
        let rebased = scene.checkout.commit_id("HEAD", &worktree);
        let source = scene.checkout.directory().display().to_string();
        git_in(
            scene.wf_path(),
            &["fetch", "--quiet", &source, "+wf/item:refs/heads/wf/item"],
        );
        assert_eq!(
            scene.wf.push_to_origin("wf/item", rebased).unwrap(),
            OriginPush::Pushed { commit: rebased }
        );
        assert_eq!(scene.at_origin("wf/item"), rebased);
    }

    #[test]
    fn a_branch_someone_else_moved_at_the_origin_is_not_overwritten() {
        let scene = Scene::new();
        let theirs = scene.checkout.work("theirs", "theirs.txt", "x\n");
        let never = scene.branch("wf/never", "never.txt");
        scene.move_origin("theirs", "wf/never");
        assert_eq!(
            scene.wf.push_to_origin("wf/never", never).unwrap(),
            OriginPush::Rejected,
            "a branch this repository never pushed"
        );
        assert_eq!(scene.at_origin("wf/never"), theirs);

        let pushed = scene.branch("wf/pushed", "pushed.txt");
        scene.wf.push_to_origin("wf/pushed", pushed).unwrap();
        scene.move_origin("theirs", "wf/pushed");
        assert_eq!(
            scene.wf.push_to_origin("wf/pushed", pushed).unwrap(),
            OriginPush::Rejected,
            "moved since this repository pushed it"
        );
        assert_eq!(scene.at_origin("wf/pushed"), theirs);
    }

    #[test]
    fn a_branch_pushed_by_another_device_is_fetched_and_pushed_over_once_rebased() {
        let scene = Scene::new();
        let first = scene.branch("wf/item", "item.txt");
        scene.move_origin("wf/item", "wf/item");
        assert_eq!(scene.wf.origin_branch("wf/item").unwrap(), None);
        assert_eq!(
            scene.wf.fetch_origin_branch("wf/item").unwrap(),
            Some(first)
        );
        let rebased = scene.checkout.work("rebased", "rebased.txt", "x\n");
        let source = scene.checkout.directory().display().to_string();
        git_in(
            scene.wf_path(),
            &["fetch", "--quiet", &source, "+rebased:refs/test/rebased"],
        );
        assert_eq!(
            scene.wf.push_to_origin("wf/item", rebased).unwrap(),
            OriginPush::Pushed { commit: rebased }
        );
    }

    #[test]
    fn a_branch_is_deleted_at_the_origin_also_when_the_origin_deleted_it_first() {
        let scene = Scene::new();
        let item = scene.branch("wf/item", "item.txt");
        scene.wf.push_to_origin("wf/item", item).unwrap();
        scene.wf.delete_origin_branch("wf/item").unwrap();
        assert_eq!(
            git_in(&scene.origin, &["branch", "--list", "wf/item"]),
            "",
            "deleted at the origin"
        );
        assert_eq!(scene.wf.origin_branch("wf/item").unwrap(), None);
        scene.wf.delete_origin_branch("wf/item").unwrap();
    }
}
