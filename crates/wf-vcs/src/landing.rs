//! How reviewed work goes onto the target: as a merge, as its own commits or as one squashed
//! commit. A squashed or replayed commit does not have the reviewed one in its history, so a ref
//! that moves with the target names it: a daemon that stops before the log has the merge finds
//! there that the work landed, and as what.

use std::collections::BTreeSet;
use std::path::Path;

use wf_core::history::WrittenCommit;
use wf_core::session::{CommitId, GitOid};

use crate::git::spawn_with_input;
use crate::{
    CommitSigning, GitCli, Landing, MergeOutcome, MergeTree, SquashAuthor, StoppedRebase, VcsError,
};

/// What the refs begin with that say what a reviewed commit landed as.
const LANDED_PREFIX: &str = "refs/wf/landed/";

/// The ref that names the commit `reviewed` was squashed or replayed into.
pub(crate) fn landed_ref(reviewed: CommitId) -> String {
    format!("{LANDED_PREFIX}{reviewed}")
}

/// The name and email of the git config, which the principal's commits have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

impl GitIdentity {
    /// The environment that makes git in another process, such as an agent's, commit as this.
    pub fn environment(&self) -> Vec<(String, String)> {
        [
            ("GIT_AUTHOR_NAME", &self.name),
            ("GIT_AUTHOR_EMAIL", &self.email),
            ("GIT_COMMITTER_NAME", &self.name),
            ("GIT_COMMITTER_EMAIL", &self.email),
        ]
        .map(|(variable, value)| (variable.to_string(), value.clone()))
        .into()
    }
}

impl GitCli {
    /// Whom the git config of this repository names.
    pub fn configured_identity(&self) -> Result<GitIdentity, VcsError> {
        let configured = |key: &'static str| {
            let found = self.run(self.repository(), &[], ["config", "--get", key])?;
            let value = found.stdout.trim();
            if value.is_empty() {
                return Err(VcsError::NotConfigured {
                    repository: self.repository().to_path_buf(),
                    key,
                });
            }
            Ok(value.to_string())
        };
        Ok(GitIdentity {
            name: configured("user.name")?,
            email: configured("user.email")?,
        })
    }

    /// The commits `head` has that `target` does not, the oldest first, as the history shows them.
    pub fn written_commits(
        &self,
        target: &str,
        head: CommitId,
    ) -> Result<Vec<WrittenCommit>, VcsError> {
        let range = format!("refs/heads/{target}..{head}");
        let listed = self
            .run(
                self.repository(),
                &[],
                [
                    "-c",
                    "log.showSignature=false",
                    "log",
                    "-z",
                    "--reverse",
                    "--format=%H%x00%an%x00%cn%x00%B",
                    &range,
                ],
            )?
            .ok()?;
        let fields: Vec<&str> = listed.split('\0').collect();
        fields
            .as_chunks()
            .0
            .iter()
            .map(|[id, author, committer, message]| {
                Ok(WrittenCommit {
                    id: self.oid("log", id)?,
                    author: author.to_string(),
                    committer: committer.to_string(),
                    message: message.trim_end().to_string(),
                })
            })
            .collect()
    }

    /// What putting `commit` onto `target` as `landing` says makes, without moving `target`.
    /// `chain` holds the commits the target was at, as for [`GitCli::merge_tree`]. Commits that
    /// have to be replayed are, in a worktree at `worktree` that is there only meanwhile, signed
    /// as `signing` says.
    pub fn landing_tree(
        &self,
        target: &str,
        commit: CommitId,
        chain: &BTreeSet<CommitId>,
        landing: &Landing,
        signing: &CommitSigning,
        worktree: &Path,
    ) -> Result<MergeTree, VcsError> {
        match landing {
            Landing::Merge { .. } => self.merge_tree(target, commit, chain),
            Landing::Squash { .. } => Ok(match self.merge_tree(target, commit, chain)? {
                // The target has all of the work, by whatever way: the commit would be empty.
                MergeTree::Clean { base, tree, .. } if tree == self.tree_of(base)? => {
                    MergeTree::Landed { commit: base }
                }
                made @ (MergeTree::Clean { .. }
                | MergeTree::Landed { .. }
                | MergeTree::Conflict { .. }
                | MergeTree::Rewritten) => made,
            }),
            Landing::Commits => {
                match self.merge_tree(target, commit, chain)? {
                    // Commit by commit it may conflict where the merge does not, or the other way
                    // round, so what the merge makes of the files does not tell.
                    MergeTree::Clean { .. } | MergeTree::Conflict { .. } => {}
                    made @ (MergeTree::Landed { .. } | MergeTree::Rewritten) => return Ok(made),
                }
                let base = self.branch_head(target)?;
                if self.is_ancestor(base, commit)? {
                    return Ok(MergeTree::Clean {
                        base,
                        tree: self.tree_of(commit)?,
                        head: commit,
                    });
                }
                let replayed = self.replay(base, commit, signing, worktree);
                let removed = self.remove_replay(worktree);
                let replayed = replayed?;
                removed?;
                replayed
                    .map(|head| {
                        Ok(if head == base {
                            // The target has the changes of every commit already.
                            MergeTree::Landed { commit: base }
                        } else {
                            MergeTree::Clean {
                                base,
                                tree: self.tree_of(head)?,
                                head,
                            }
                        })
                    })
                    .unwrap_or_else(|paths| Ok(MergeTree::Conflict { paths }))
            }
        }
    }

    /// Replays the commits `commit` has and `base` lacks onto `base`, and returns the last, or the
    /// files that conflict. Git's own rebase does it, so that authors, dates and messages stay,
    /// and what the target has already is left out.
    fn replay(
        &self,
        base: CommitId,
        commit: CommitId,
        signing: &CommitSigning,
        worktree: &Path,
    ) -> Result<Result<CommitId, Vec<String>>, VcsError> {
        // A daemon that stopped meanwhile leaves one behind, with the rebase halfway.
        self.remove_replay(worktree)?;
        let CommitId::Git(work) = commit;
        self.check_out_tree(worktree, work)?;
        let mut args = signing.arguments();
        args.extend(
            [
                "-c",
                "rebase.rebaseMerges=false",
                "rebase",
                // As for the rebase of a submission: the config may choose the apply backend.
                "--merge",
                "--no-autosquash",
                "--no-autostash",
                "--no-update-refs",
                &base.to_string(),
            ]
            .map(str::to_string),
        );
        let identity = self.own_environment();
        let mut environment: Vec<(&str, &str)> = pairs(&identity).collect();
        environment.push(("GIT_EDITOR", "true"));
        let rebased = self.run(worktree, &environment, &args)?;
        if !rebased.success {
            return match self.stopped_rebase(worktree)? {
                StoppedRebase::Conflict { paths } => Ok(Err(paths)),
                StoppedRebase::Stopped | StoppedRebase::NotStopped => Err(rebased.error()),
            };
        }
        let head = self.run(worktree, &[], ["rev-parse", "HEAD"])?.ok()?;
        Ok(Ok(self.oid("rev-parse", &head)?))
    }

    fn remove_replay(&self, worktree: &Path) -> Result<(), VcsError> {
        match std::fs::remove_dir_all(worktree) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            Ok(()) | Err(_) => {}
        }
        self.prune_worktrees()
    }

    /// Puts work onto `target`, at `base`, as [`GitCli::landing_tree`] made it: `tree` with `head`
    /// as the last commit of the work, whose `reviewed` commit is what was approved. Never a
    /// conflict: the outcome is what landed, or `target` no longer at `base`.
    #[allow(clippy::too_many_arguments)]
    pub fn land(
        &self,
        target: &str,
        base: CommitId,
        tree: GitOid,
        head: CommitId,
        reviewed: CommitId,
        landing: &Landing,
        signing: &CommitSigning,
    ) -> Result<MergeOutcome, VcsError> {
        let new = match landing {
            Landing::Merge { message } => {
                self.commit_tree(tree, &[base, head], message, &[], signing)?
            }
            Landing::Commits => head,
            Landing::Squash { message, author } => {
                self.squash(tree, base, head, message, *author, signing)?
            }
        };
        let reference = format!("refs/heads/{target}");
        let mut updates = format!("update {reference} {new} {base}\n");
        if !self.is_ancestor(reviewed, new)? {
            updates.push_str(&format!("update {} {new}\n", landed_ref(reviewed)));
        }
        // One transaction: both references move, or neither. The target only from `base`, so a
        // push of the principal that landed first is never overwritten.
        let updated = spawn_with_input(self.repository(), &[], ["update-ref", "--stdin"], updates)?;
        match updated.ok() {
            Ok(_) => Ok(MergeOutcome::Merged { commit: new }),
            Err(_) if self.branch_head(target)? != base => Ok(MergeOutcome::TargetMoved),
            Err(error) => Err(error),
        }
    }

    /// The commit that a branch at the origin has for the work reviewed at `commit`, which goes
    /// into the target at `tip` as `landing` says: that commit itself, or one with all of its
    /// changes when they are squashed, on the commit of the target the work began at. `known` is
    /// where the branch is now, which stays when it has the work already.
    pub fn commit_for_origin(
        &self,
        known: Option<CommitId>,
        tip: CommitId,
        commit: CommitId,
        landing: &Landing,
        signing: &CommitSigning,
    ) -> Result<CommitId, VcsError> {
        if let Some(known) = known
            && self.has_work(known, tip, commit, landing)?
        {
            return Ok(known);
        }
        match (landing, self.merge_base(tip, commit)?) {
            (Landing::Squash { message, author }, Some(base)) => self.squash(
                self.tree_of(commit)?,
                base,
                commit,
                message,
                *author,
                signing,
            ),
            // Without a commit in common there is nothing to squash onto: the origin says that
            // it cannot merge.
            (Landing::Squash { .. }, None) | (Landing::Merge { .. } | Landing::Commits, _) => {
                Ok(commit)
            }
        }
    }

    /// Whether `known` is what [`GitCli::commit_for_origin`] makes of the same work. Another
    /// device may have made it, at another time and with another signature, so what tells is what
    /// it has: the files, the parent and the message.
    pub fn has_work(
        &self,
        known: CommitId,
        tip: CommitId,
        commit: CommitId,
        landing: &Landing,
    ) -> Result<bool, VcsError> {
        let message = match landing {
            Landing::Merge { .. } | Landing::Commits => return Ok(known == commit),
            Landing::Squash { message, .. } => message,
        };
        let Some(base) = self.merge_base(tip, commit)? else {
            return Ok(known == commit);
        };
        let shown = self
            .run(
                self.repository(),
                &[],
                [
                    "-c",
                    "log.showSignature=false",
                    "log",
                    "--max-count=1",
                    "--format=%T%x00%P%x00%B",
                    &known.to_string(),
                ],
            )?
            .ok()?;
        let expected = format!("{}\0{base}\0{}", self.tree_of(commit)?, message.trim_end());
        Ok(shown.trim_end() == expected)
    }

    /// Commits `tree` on `base` with `message`, as the one commit of the work that ends in `head`.
    fn squash(
        &self,
        tree: GitOid,
        base: CommitId,
        head: CommitId,
        message: &str,
        author: SquashAuthor,
        signing: &CommitSigning,
    ) -> Result<CommitId, VcsError> {
        let author = match author {
            SquashAuthor::AsConfigured => None,
            SquashAuthor::OfTheWork => Some(self.author_of(head)?),
        };
        let environment: Vec<(&str, &str)> = author.iter().flat_map(as_author).collect();
        self.commit_tree(tree, &[base], message, &environment, signing)
    }

    /// Forgets what `reviewed` landed as, once the log says it.
    pub fn forget_landing(&self, reviewed: CommitId) -> Result<(), VcsError> {
        let reference = landed_ref(reviewed);
        self.run(self.repository(), &[], ["update-ref", "-d", &reference])?
            .ok()?;
        Ok(())
    }

    fn commit_tree(
        &self,
        tree: GitOid,
        parents: &[CommitId],
        message: &str,
        environment: &[(&str, &str)],
        signing: &CommitSigning,
    ) -> Result<CommitId, VcsError> {
        // Unlike `git commit`, `commit-tree` signs only when told to.
        let sign = match signing {
            CommitSigning::AsConfigured if self.signs_commits()? => "-S",
            CommitSigning::Key(_) => "-S",
            CommitSigning::AsConfigured | CommitSigning::Unsigned => "--no-gpg-sign",
        };
        let mut args = signing.arguments();
        args.extend(["commit-tree", sign, &tree.to_string()].map(str::to_string));
        for parent in parents {
            args.extend(["-p".to_string(), parent.to_string()]);
        }
        args.extend(["-m", message].map(str::to_string));
        let own = self.own_environment();
        let environment: Vec<(&str, &str)> =
            pairs(&own).chain(environment.iter().copied()).collect();
        let made = self.run(self.repository(), &environment, &args)?.ok()?;
        self.oid("commit-tree", &made)
    }

    /// The environment of the commits the daemon makes: whom the git config names, not whom the
    /// environment of the daemon does, which an agent's session may have started. Without a name
    /// or an email in the config, git finds one as it does for any commit.
    fn own_environment(&self) -> Vec<(String, String)> {
        self.configured_identity()
            .map(|identity| identity.environment())
            .unwrap_or_default()
    }

    fn author_of(&self, commit: CommitId) -> Result<GitIdentity, VcsError> {
        let listed = self
            .run(
                self.repository(),
                &[],
                [
                    "-c",
                    "log.showSignature=false",
                    "log",
                    "--max-count=1",
                    "--format=%an%x00%ae",
                    &commit.to_string(),
                ],
            )?
            .ok()?;
        let (name, email) = listed.trim_end().split_once('\0').unwrap_or_default();
        Ok(GitIdentity {
            name: name.to_string(),
            email: email.to_string(),
        })
    }
}

fn pairs(environment: &[(String, String)]) -> impl Iterator<Item = (&str, &str)> {
    environment
        .iter()
        .map(|(variable, value)| (variable.as_str(), value.as_str()))
}

fn as_author(identity: &GitIdentity) -> [(&str, &str); 2] {
    [
        ("GIT_AUTHOR_NAME", &identity.name),
        ("GIT_AUTHOR_EMAIL", &identity.email),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Work;
    use crate::testing::{TestRepository, git_in};

    const MESSAGE: &str = "Parse durations\n\nTask: #k3f7ab";

    fn squash(author: SquashAuthor) -> Landing {
        Landing::Squash {
            message: MESSAGE.into(),
            author,
        }
    }

    fn made(repo: &TestRepository, work: CommitId, landing: &Landing) -> MergeTree {
        repo.git
            .landing_tree(
                "main",
                work,
                &BTreeSet::new(),
                landing,
                &CommitSigning::Unsigned,
                &repo.worktree_path("replay"),
            )
            .unwrap()
    }

    fn land(repo: &TestRepository, work: CommitId, landing: &Landing) -> CommitId {
        let MergeTree::Clean { base, tree, head } = made(repo, work, landing) else {
            panic!("the work goes cleanly onto the target");
        };
        let signing = CommitSigning::Unsigned;
        let landed = repo
            .git
            .land("main", base, tree, head, work, landing, &signing)
            .unwrap();
        let MergeOutcome::Merged { commit } = landed else {
            panic!("not landed: {landed:?}");
        };
        commit
    }

    /// `format` of each commit of `main` after `base`, the oldest first.
    fn log(repo: &TestRepository, base: CommitId, format: &str) -> Vec<String> {
        let (format, range) = (format!("--format={format}"), format!("{base}..main"));
        git_in(&repo.directory(), &["log", "--reverse", &format, &range])
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Two commits by an agent on the branch `work`.
    fn agents_work(repo: &TestRepository) -> CommitId {
        let path = repo.worktree_path("work");
        repo.prepare_worktree("work", &path, "main");
        for name in ["a.txt", "b.txt"] {
            repo.write(&path, name, name);
            git_in(&path, &["add", "--all"]);
            let author = "--author=@ada/coder <ada@example.com>";
            let message = format!("add {name}");
            git_in(&path, &["commit", "--quiet", author, "-m", &message]);
        }
        repo.commit_id("HEAD", &path)
    }

    fn commit_to_main(repo: &TestRepository, name: &str) -> CommitId {
        repo.write(&repo.directory(), name, "main");
        repo.commit(&repo.directory(), &format!("main changes {name}"))
    }

    #[test]
    fn commits_on_the_tip_of_the_target_are_fast_forwarded_to_as_they_are() {
        let repo = TestRepository::new();
        let (base, work) = (repo.main(), agents_work(&repo));
        assert_eq!(land(&repo, work, &Landing::Commits), work);
        assert_eq!(repo.main(), work);
        assert_eq!(log(&repo, base, "%s"), ["add a.txt", "add b.txt"]);
        assert_eq!(
            made(&repo, work, &Landing::Commits),
            MergeTree::Landed { commit: work }
        );
    }

    #[test]
    fn commits_are_replayed_onto_a_target_that_moved_and_keep_their_authors() {
        let repo = TestRepository::new();
        let work = agents_work(&repo);
        let moved = commit_to_main(&repo, "c.txt");
        let landed = land(&repo, work, &Landing::Commits);
        assert_ne!(landed, work);
        assert_eq!(repo.main(), landed);
        assert_eq!(
            log(&repo, moved, "%s|%an|%cn|%p").len(),
            2,
            "a line of two commits"
        );
        assert_eq!(
            log(&repo, moved, "%s by %an, %cn"),
            [
                "add a.txt by @ada/coder, Test",
                "add b.txt by @ada/coder, Test"
            ]
        );
        assert_eq!(repo.parents(landed).len(), 1);
        assert!(!repo.worktree_path("replay").exists());

        // The daemon stopped before the log had it: it is found, also after the target went on.
        commit_to_main(&repo, "d.txt");
        let again = made(&repo, work, &Landing::Commits);
        assert_eq!(again, MergeTree::Landed { commit: landed });
        repo.git.forget_landing(work).unwrap();
        repo.git.forget_landing(work).unwrap();
    }

    #[test]
    fn a_replay_that_conflicts_names_the_files_and_the_next_one_starts_over() {
        let repo = TestRepository::new();
        let work = agents_work(&repo);
        let moved = commit_to_main(&repo, "b.txt");
        for _ in 0..2 {
            assert_eq!(
                made(&repo, work, &Landing::Commits),
                MergeTree::Conflict {
                    paths: vec!["b.txt".into()]
                }
            );
        }
        assert_eq!(repo.main(), moved);
        assert!(!repo.worktree_path("replay").exists());
    }

    #[test]
    fn a_replay_that_was_stopped_halfway_is_made_again() {
        let repo = TestRepository::new();
        let work = agents_work(&repo);
        let conflicting = commit_to_main(&repo, "b.txt");
        let worktree = repo.worktree_path("replay");
        let signing = CommitSigning::Unsigned;
        let stopped = repo.git.replay(conflicting, work, &signing, &worktree);
        assert!(stopped.unwrap().is_err() && worktree.exists());
        git_in(&repo.directory(), &["rm", "--quiet", "b.txt"]);
        repo.commit(&repo.directory(), "main drops b.txt");
        let landed = land(&repo, work, &Landing::Commits);
        assert_eq!(repo.main(), landed);
    }

    #[test]
    fn work_the_target_has_already_lands_as_nothing_new() {
        let repo = TestRepository::new();
        let work = agents_work(&repo);
        commit_to_main(&repo, "c.txt");
        git_in(
            &repo.directory(),
            &["cherry-pick", "main..work", "--allow-empty"],
        );
        let tip = repo.main();
        for landing in [Landing::Commits, squash(SquashAuthor::OfTheWork)] {
            assert_eq!(
                made(&repo, work, &landing),
                MergeTree::Landed { commit: tip }
            );
        }
    }

    #[test]
    fn squashed_work_is_one_commit_with_the_message_by_whom_it_says() {
        for (author, name) in [
            (SquashAuthor::OfTheWork, "@ada/coder"),
            (SquashAuthor::AsConfigured, "Test"),
        ] {
            let repo = TestRepository::new();
            let work = agents_work(&repo);
            let moved = commit_to_main(&repo, "c.txt");
            let landed = land(&repo, work, &squash(author));
            assert_eq!(repo.parents(landed), [moved.to_string()]);
            let show = |format: &str| {
                git_in(
                    &repo.directory(),
                    &["log", "-1", &format!("--format={format}"), "main"],
                )
            };
            assert_eq!(show("%B"), MESSAGE);
            assert_eq!(show("%an, %cn"), format!("{name}, Test"));
            let brought_in = Work::Merged {
                merge: landed,
                onto: Some(moved),
                commit: work,
            };
            let files = repo.git.file_diffs(&brought_in).unwrap();
            assert_eq!(files.len(), 2, "a.txt and b.txt, not c.txt");

            commit_to_main(&repo, "d.txt");
            assert_eq!(
                made(&repo, work, &squash(author)),
                MergeTree::Landed { commit: landed }
            );
            let shown = repo.git.landed_work(work, "main").unwrap();
            assert!(matches!(shown, Some(Work::Merged { merge, .. }) if merge == landed));
        }
    }

    #[test]
    fn a_landing_that_the_target_lost_is_made_again() {
        let repo = TestRepository::new();
        let (base, work) = (repo.main(), agents_work(&repo));
        let landing = squash(SquashAuthor::OfTheWork);
        let lost = land(&repo, work, &landing);
        git_in(
            &repo.directory(),
            &["reset", "--hard", "--quiet", &base.to_string()],
        );
        let winner = commit_to_main(&repo, "c.txt");
        let landed = land(&repo, work, &landing);
        assert_ne!(landed, lost);
        assert_eq!(repo.parents(landed), [winner.to_string()]);
    }

    #[test]
    fn a_target_that_moved_before_the_work_landed_is_left_alone() {
        for landing in [Landing::Commits, squash(SquashAuthor::OfTheWork)] {
            let repo = TestRepository::new();
            let work = agents_work(&repo);
            let MergeTree::Clean { base, tree, head } = made(&repo, work, &landing) else {
                panic!("the work goes cleanly onto the target");
            };
            let moved = commit_to_main(&repo, "c.txt");
            let signing = CommitSigning::Unsigned;
            let outcome = repo
                .git
                .land("main", base, tree, head, work, &landing, &signing);
            assert_eq!(outcome.unwrap(), MergeOutcome::TargetMoved);
            assert_eq!(repo.main(), moved);
            // Neither reference moved, so nothing says that it landed.
            assert_eq!(repo.git.find_commit(&landed_ref(work)).unwrap(), None);
        }
    }

    #[test]
    fn the_commits_of_the_work_are_told_with_their_names_and_whole_messages() {
        let repo = TestRepository::new();
        let path = repo.worktree_path("work");
        repo.prepare_worktree("work", &path, "main");
        repo.write(&path, "a.txt", "a");
        let first = repo.commit(&path, "one\n\nbody\n\nCo-Authored-By: A <a@example.com>");
        repo.write(&path, "a.txt", "b");
        let second = repo.commit(&path, "two");
        let written = repo.git.written_commits("main", second).unwrap();
        assert_eq!(
            written
                .iter()
                .map(|commit| (commit.id, commit.message.as_str()))
                .collect::<Vec<_>>(),
            [
                (first, "one\n\nbody\n\nCo-Authored-By: A <a@example.com>"),
                (second, "two")
            ]
        );
        assert!(
            written
                .iter()
                .all(|commit| commit.author == "Test" && commit.committer == "Test")
        );
        assert_eq!(repo.git.written_commits("main", repo.main()).unwrap(), []);
    }

    #[test]
    fn squashed_work_goes_to_the_origin_as_one_commit_that_another_device_recognizes() {
        let repo = TestRepository::new();
        let base = repo.main();
        repo.work("work", "a.txt", "a\n");
        let again = |file: &str| {
            let worktree = repo.worktree_path("work");
            repo.write(&worktree, file, "x\n");
            repo.commit(&worktree, "wip")
        };
        let work = again("b.txt");
        // The target went on since the work began.
        let ahead = repo.work("ahead", "c.txt", "c\n");
        let landing = squash(SquashAuthor::OfTheWork);
        let make = |known, tip, commit, landing: &Landing| {
            repo.git
                .commit_for_origin(known, tip, commit, landing, &CommitSigning::Unsigned)
                .unwrap()
        };
        let pushed = make(None, ahead, work, &landing);
        let shown = |format: &str| {
            git_in(
                &repo.directory(),
                &[
                    "log",
                    "-1",
                    &format!("--format={format}"),
                    &pushed.to_string(),
                ],
            )
        };
        assert_eq!(shown("%P"), base.to_string());
        assert_eq!(shown("%B").trim_end(), MESSAGE);
        assert_eq!(
            repo.git.tree_of(pushed).unwrap(),
            repo.git.tree_of(work).unwrap()
        );

        // Made by another device: the same work at another time.
        let elsewhere = git_in(
            &repo.directory(),
            &[
                "-c",
                "user.name=Other",
                "-c",
                "user.email=other@example.com",
                "commit-tree",
                &format!("{work}^{{tree}}"),
                "-p",
                &base.to_string(),
                "-m",
                MESSAGE,
            ],
        );
        let elsewhere = CommitId::Git(elsewhere.parse().unwrap());
        assert_ne!(elsewhere, pushed);
        assert_eq!(make(Some(elsewhere), ahead, work, &landing), elsewhere);

        let more = again("d.txt");
        let has_work =
            |commit, landing: &Landing| repo.git.has_work(pushed, ahead, commit, landing).unwrap();
        assert!(has_work(work, &landing));
        assert!(!has_work(more, &landing), "other files");
        let reworded = Landing::Squash {
            message: "Parse units".into(),
            author: SquashAuthor::OfTheWork,
        };
        assert!(!has_work(work, &reworded), "another message");
        assert_eq!(make(Some(pushed), ahead, work, &Landing::Commits), work);
    }
}
