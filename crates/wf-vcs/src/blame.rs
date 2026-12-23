//! From a line of a file to the commit that wrote it, and from a commit to what brought it into a
//! branch: the git side of `wf blame`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use wf_core::id::TaskId;
use wf_core::session::{CommitId, GitOid};

use crate::git::{NO_TRANSPORT, spawn};
use crate::{GitCli, ITEM_BRANCH_PREFIX, VcsError, item_name};

/// Where a line of a file in a checkout comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlamedLine {
    /// No commit has it yet.
    Uncommitted {
        text: String,
    },
    Committed(CommittedLine),
}

/// A line as the commit that wrote it has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedLine {
    pub commit: CommitId,
    pub author: String,
    /// When it was written, in seconds since the Unix epoch.
    pub author_time: i64,
    /// The first line of the commit's message.
    pub summary: String,
    /// The file's path in the commit, relative to the top of the repository. It may have been
    /// renamed since.
    pub path: String,
    /// The lines of the file in the commit.
    pub file: Vec<String>,
    /// Which of them it is, from 0.
    pub index: usize,
}

impl CommittedLine {
    pub fn text(&self) -> &str {
        &self.file[self.index]
    }
}

/// The variable [`without_filters`] takes the empty value from.
const EMPTY: (&str, &str) = ("WF_EMPTY", "");

/// Git options that turn off every filter the config at `directory` names. `git blame` runs the
/// clean filter of a file on it as it is in the checkout, and has no flag against that.
fn without_filters(directory: &Path) -> Result<Vec<String>, VcsError> {
    let listed = spawn(
        directory,
        &[],
        [
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\.",
        ],
    )?;
    // It fails when there is none. Where the config cannot be read, so does the blame.
    let filters: BTreeSet<&str> = listed
        .stdout
        .split('\0')
        .filter_map(|key| key.rsplit_once('.'))
        .map(|(filter, _)| filter)
        .collect();
    Ok(filters
        .into_iter()
        .flat_map(|filter| {
            // Not `-c`, which ends the key at the first `=`, and the name of a filter may have one.
            ["clean", "process", "required"].map(|key| format!("{filter}.{key}={}", EMPTY.0))
        })
        .flat_map(|config| ["--config-env".to_owned(), config])
        .collect())
}

/// Who wrote line `number`, from 1, of `file` as it is in the checkout at `directory`, which a
/// relative `file` starts from. A commit that only changed white space did not write the line.
///
/// Nothing the config or the attributes of the checkout name is run: agents may ask this without
/// their principal. So the file is compared as it is, without its clean filter or `textconv`.
pub fn blame_line(directory: &Path, file: &Path, number: u32) -> Result<BlamedLine, VcsError> {
    let range = format!("{number},{number}");
    let file = file.to_string_lossy();
    let mut arguments = without_filters(directory)?;
    arguments.extend(
        [
            "blame",
            "--no-textconv",
            "-w",
            "--porcelain",
            "-L",
            &range,
            "--",
            &file,
        ]
        .map(str::to_owned),
    );
    let output = spawn(directory, &[NO_TRANSPORT, EMPTY], arguments)?.ok()?;
    let unexpected = || VcsError::UnexpectedOutput {
        command: "blame --porcelain".into(),
        output: output.clone(),
    };
    let mut lines = output.lines();
    // `<commit> <line in the commit> <line in the file> <lines in the group>`
    let mut header = lines
        .next()
        .ok_or_else(unexpected)?
        .split_whitespace()
        .map(str::to_owned);
    let commit: GitOid = header
        .next()
        .and_then(|commit| commit.parse().ok())
        .ok_or_else(unexpected)?;
    let original: usize = header
        .next()
        .and_then(|line| line.parse().ok())
        .ok_or_else(unexpected)?;
    let (mut author, mut author_time, mut summary, mut path, mut text) =
        (None, None, None, None, None);
    for line in lines {
        if let Some(line) = line.strip_prefix('\t') {
            text = Some(line.to_owned());
        } else if let Some(name) = line.strip_prefix("author ") {
            author = Some(name.to_owned());
        } else if let Some(time) = line.strip_prefix("author-time ") {
            author_time = time.parse().ok();
        } else if let Some(line) = line.strip_prefix("summary ") {
            summary = Some(line.to_owned());
        } else if let Some(name) = line.strip_prefix("filename ") {
            path = Some(crate::diff::unquote(name));
        }
    }
    // Git names what is not committed by a commit of zeros.
    if commit == GitOid::from_bytes([0; 20]) {
        return Ok(BlamedLine::Uncommitted {
            text: text.unwrap_or_default(),
        });
    }
    let path = path.ok_or_else(unexpected)?;
    let content = spawn(
        directory,
        &[NO_TRANSPORT],
        ["cat-file", "blob", &format!("{commit}:{path}")],
    )?
    .ok()?;
    let file: Vec<String> = content.lines().map(str::to_owned).collect();
    let index = original
        .checked_sub(1)
        .filter(|index| *index < file.len())
        .ok_or_else(unexpected)?;
    Ok(BlamedLine::Committed(CommittedLine {
        commit: CommitId::Git(commit),
        author: author.unwrap_or_default(),
        author_time: author_time.ok_or_else(unexpected)?,
        summary: summary.unwrap_or_default(),
        path,
        file,
        index,
    }))
}

/// What the message of a commit starts with, and who wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSummary {
    /// The first line of its message.
    pub summary: String,
    pub author: String,
    /// When it was written, in seconds since the Unix epoch.
    pub author_time: i64,
}

/// How a commit got into a branch: itself and every commit of the branch that has it in its
/// history.
#[derive(Clone, Debug)]
pub struct Arrival {
    commit: CommitId,
    /// The commits that have it, each with its first parent.
    first_parents: HashMap<CommitId, CommitId>,
    line: Vec<CommitId>,
}

impl Arrival {
    /// Whether `later`, a commit of the branch, is the commit or has it.
    pub fn is_in(&self, later: CommitId) -> bool {
        later == self.commit || self.first_parents.contains_key(&later)
    }

    /// The first parent of `later`, a commit that has it; `None` for the commit itself.
    pub fn first_parent(&self, later: CommitId) -> Option<CommitId> {
        self.first_parents.get(&later).copied()
    }

    /// The commits of the branch's own line, its first parents, that have it, the oldest first.
    /// The first of them is the one that brought it in: a merge, or the commit itself.
    pub fn line(&self) -> &[CommitId] {
        &self.line
    }

    /// Whether the commit is on the branch's own line, so that no merge brought it in.
    pub fn is_on_line(&self) -> bool {
        self.line.first() == Some(&self.commit)
    }
}

impl GitCli {
    /// How `commit` got into the branch at `head`; `None` when that does not have it.
    pub fn arrival(&self, commit: CommitId, head: CommitId) -> Result<Option<Arrival>, VcsError> {
        if self.find_commit(&commit.to_string())?.is_none() || !self.is_ancestor(commit, head)? {
            return Ok(None);
        }
        let listed = self
            .run(
                self.repository(),
                &[],
                [
                    "log",
                    "--format=%H %P",
                    "--ancestry-path",
                    &format!("{commit}..{head}"),
                ],
            )?
            .ok()?;
        let mut first_parents = HashMap::new();
        for line in listed.lines() {
            let mut ids = line.split(' ').map(|id| self.oid("log", id));
            // Each has a parent, as it has `commit` in its history.
            if let (Some(later), Some(parent)) = (ids.next(), ids.next()) {
                first_parents.insert(later?, parent?);
            }
        }
        let mut line = Vec::new();
        let mut at = head;
        while let Some(parent) = first_parents.get(&at) {
            line.push(at);
            at = *parent;
        }
        if at == commit {
            line.push(at);
        }
        line.reverse();
        Ok(Some(Arrival {
            commit,
            first_parents,
            line,
        }))
    }

    pub fn commit_summary(&self, commit: CommitId) -> Result<CommitSummary, VcsError> {
        let shown = self
            .run(
                self.repository(),
                &[NO_TRANSPORT],
                [
                    "log",
                    "--max-count=1",
                    "--format=%an%x00%at%x00%s",
                    &commit.to_string(),
                ],
            )?
            .ok()?;
        let mut fields = shown.trim_end_matches('\n').splitn(3, '\0');
        let (Some(author), Some(Ok(author_time)), Some(summary)) =
            (fields.next(), fields.next().map(str::parse), fields.next())
        else {
            return Err(VcsError::UnexpectedOutput {
                command: "log".into(),
                output: shown.clone(),
            });
        };
        Ok(CommitSummary {
            summary: summary.to_owned(),
            author: author.to_owned(),
            author_time,
        })
    }

    /// Whether `commit` has more than one parent.
    pub fn is_merge(&self, commit: CommitId) -> Result<bool, VcsError> {
        Ok(self.find_commit(&format!("{commit}^2"))?.is_some())
    }

    /// Whether `commit` is one of the commits of `work` rebased: a rebase, as an origin merges
    /// a pull request, keeps a commit's author, its date and the first line of its message.
    pub fn is_rebased_from(&self, commit: CommitId, work: CommitId) -> Result<bool, VcsError> {
        const IDENTITY: &str = "--format=%an%x00%ae%x00%at%x00%s";
        let (commit, work) = (commit.to_string(), work.to_string());
        let identity = self
            .run(
                self.repository(),
                &[],
                ["log", "--max-count=1", IDENTITY, &commit],
            )?
            .ok()?;
        let before = format!("{commit}^@");
        let listed = self
            .run(
                self.repository(),
                &[],
                ["log", IDENTITY, &work, "--not", &before],
            )?
            .ok()?;
        Ok(listed.lines().any(|line| line == identity.trim_end()))
    }

    /// Which of `tasks` has `commit` on its branch in this repository.
    pub fn task_with_commit(
        &self,
        commit: CommitId,
        tasks: impl IntoIterator<Item = TaskId>,
    ) -> Result<Option<TaskId>, VcsError> {
        if self.find_commit(&commit.to_string())?.is_none() {
            return Ok(None);
        }
        let listed = self
            .run(
                self.repository(),
                &[NO_TRANSPORT],
                [
                    "for-each-ref",
                    "--format=%(refname:strip=2)",
                    "--contains",
                    &commit.to_string(),
                    &format!("refs/heads/{ITEM_BRANCH_PREFIX}"),
                ],
            )?
            .ok()?;
        let named: HashSet<&str> = listed
            .lines()
            .filter_map(|branch| branch.strip_prefix(ITEM_BRANCH_PREFIX))
            .collect();
        Ok(tasks
            .into_iter()
            .find(|task| named.contains(item_name(*task).as_str())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestRepository, git_in};

    fn committed(line: BlamedLine) -> CommittedLine {
        match line {
            BlamedLine::Committed(line) => line,
            BlamedLine::Uncommitted { text } => panic!("not committed: {text}"),
        }
    }

    /// Another commit on `branch`, which [`TestRepository::work`] made.
    fn work_on(test: &TestRepository, branch: &str, name: &str) -> CommitId {
        let path = test.worktree_path(branch);
        test.write(&path, name, name);
        test.commit(&path, &format!("change {name}"))
    }

    #[test]
    fn a_line_is_told_with_its_commit_and_the_file_as_it_was_there() {
        let test = TestRepository::new();
        let directory = test.directory();
        test.write(&directory, "a b.txt", "one\n  two\nthree\nfour\nfive\n");
        let wrote = test.commit(&directory, "write it");
        git_in(&directory, &["mv", "a b.txt", "renamed.txt"]);
        test.write(
            &directory,
            "renamed.txt",
            "zero\none\n    two\nthree\nfour\nfive\n",
        );
        test.commit(&directory, "move and indent it");
        test.write(
            &directory,
            "renamed.txt",
            "zero\none\n    two\nthree\nfour\nfive\nsix\n",
        );

        let line = committed(blame_line(&directory, Path::new("renamed.txt"), 3).unwrap());
        assert_eq!(line.commit, wrote);
        assert_eq!(line.summary, "write it");
        assert_eq!((line.path.as_str(), line.text()), ("a b.txt", "  two"));

        assert_eq!(
            blame_line(&directory, Path::new("renamed.txt"), 7).unwrap(),
            BlamedLine::Uncommitted { text: "six".into() }
        );
        let error = blame_line(&directory, Path::new("renamed.txt"), 9).unwrap_err();
        assert!(error.to_string().contains("only 7 lines"), "{error}");
    }

    /// A repository with two commits of `file.txt`, and a program that leaves a file when it runs.
    struct Trapped {
        test: TestRepository,
        program: String,
        ran: std::path::PathBuf,
    }

    impl Trapped {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;

            let test = TestRepository::new();
            let program = test.root.path().join("program");
            let ran = test.root.path().join("ran");
            std::fs::write(&program, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                program: program.to_str().unwrap().to_owned(),
                test,
                ran,
            }
        }

        fn configure(&self, directory: &Path, keys: &[&str]) {
            for key in keys {
                git_in(directory, &["config", key, &self.program]);
            }
        }
    }

    #[test]
    fn no_filter_or_textconv_of_the_checkout_runs() {
        let trapped = Trapped::new();
        let directory = trapped.test.directory();
        trapped.configure(
            &directory,
            &[
                "filter.one.clean",
                "filter.a=b.c.clean",
                "filter.two.process",
                "diff.shown.textconv",
                "core.fsmonitor",
            ],
        );
        git_in(&directory, &["config", "filter.one.required", "true"]);
        for attributes in ["filter=one", "filter=a=b.c", "filter=two", "diff=shown"] {
            trapped
                .test
                .write(&directory, ".gitattributes", &format!("* {attributes}\n"));
            trapped
                .test
                .write(&directory, "file.txt", "one\ntwo\nthree\nfour\n");
            let blamed = |number| blame_line(&directory, Path::new("file.txt"), number).unwrap();
            assert_eq!(committed(blamed(2)).text(), "two", "{attributes}");
            assert_eq!(
                blamed(4),
                BlamedLine::Uncommitted {
                    text: "four".into()
                },
                "{attributes}"
            );
            assert!(!trapped.ran.exists(), "{attributes}");
        }
    }

    #[test]
    fn no_program_for_signatures_runs() {
        let trapped = Trapped::new();
        let directory = trapped.test.directory();
        let raw = git_in(&directory, &["cat-file", "commit", "HEAD"]);
        let (header, message) = raw.split_once("\n\n").unwrap();
        let signature = "-----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----";
        trapped.test.write(
            trapped.test.root.path(),
            "signed",
            &format!("{header}\ngpgsig {signature}\n\n{message}\n"),
        );
        let signed = git_in(
            &directory,
            &["hash-object", "-t", "commit", "-w", "../signed"],
        );
        git_in(&directory, &["config", "log.showSignature", "true"]);
        trapped.configure(&directory, &["gpg.program"]);

        let commit = trapped.test.commit_id(&signed, &directory);
        assert_eq!(
            trapped.test.git.commit_summary(commit).unwrap().summary,
            "first"
        );
        assert!(!trapped.ran.exists());
    }

    #[test]
    fn nothing_is_fetched_with_the_programs_of_a_partial_clone() {
        let trapped = Trapped::new();
        let source = trapped.test.directory();
        git_in(&source, &["config", "uploadpack.allowFilter", "true"]);
        let partial = trapped.test.root.path().join("partial");
        let url = format!("file://{}", source.display());
        git_in(
            trapped.test.root.path(),
            &[
                "clone",
                "--quiet",
                "--no-checkout",
                "--filter=blob:none",
                &url,
                "partial",
            ],
        );
        trapped.test.write(&partial, "file.txt", "one\n");
        git_in(&partial, &["config", "protocol.ext.allow", "always"]);
        let remote = format!("ext::{}", trapped.program);
        git_in(&partial, &["config", "remote.origin.url", &remote]);

        blame_line(&partial, Path::new("file.txt"), 1).unwrap_err();
        let unknown = "1234567890123456789012345678901234567890";
        let git = GitCli::open(&partial).unwrap();
        assert_eq!(git.find_commit(unknown).unwrap(), None);
        assert!(!trapped.ran.exists());
    }

    #[test]
    fn a_commit_deep_in_a_branch_was_brought_in_by_the_merge_of_the_branch() {
        let test = TestRepository::new();
        let directory = test.directory();
        let before = test.main();
        let first = test.work("wf/one", "one.txt", "one\n");
        let second = work_on(&test, "wf/one", "more.txt");
        assert!(test.git.arrival(first, test.main()).unwrap().is_none());
        for next in ["next.txt", "last.txt"] {
            git_in(
                &directory,
                &["merge", "--quiet", "--no-ff", "-m", "Merge one", "wf/one"],
            );
            work_on(&test, "wf/one", next);
        }
        let head = test.main();
        let merge = test.commit_id("HEAD^", &directory);
        let arrival = |commit| test.git.arrival(commit, head).unwrap().unwrap();

        let of_first = arrival(first);
        assert_eq!(of_first.line(), [merge, head]);
        assert!(!of_first.is_on_line());
        assert!(of_first.is_in(first) && of_first.is_in(second) && of_first.is_in(merge));
        assert!(!of_first.is_in(before));
        assert_eq!(of_first.first_parent(merge), Some(before));

        assert_eq!(arrival(before).line(), [before, merge, head]);
        assert_eq!(arrival(head).line(), [head]);
        assert!(arrival(before).is_on_line() && arrival(head).is_on_line());
        assert!(test.git.is_merge(merge).unwrap());
        assert!(!test.git.is_merge(first).unwrap());
    }

    #[test]
    fn a_commit_is_told_with_its_author_and_the_first_line_of_its_message() {
        let test = TestRepository::new();
        let commit = test.work("wf/one", "one.txt", "one\n");
        git_in(
            &test.worktree_path("wf/one"),
            &[
                "commit", "--quiet", "--amend", "-m", "Count", "-m", "To one.",
            ],
        );
        let amended = test.commit_id("HEAD", &test.worktree_path("wf/one"));
        assert_ne!(amended, commit);
        let summary = test.git.commit_summary(amended).unwrap();
        assert_eq!(summary.summary, "Count");
        assert!(!summary.author.is_empty() && summary.author_time > 0);
    }

    #[test]
    fn a_rebased_commit_is_known_by_its_author_date_and_message() {
        let test = TestRepository::new();
        let directory = test.directory();
        let first = test.work("wf/one", "one.txt", "one\n");
        let work = work_on(&test, "wf/one", "two.txt");
        test.write(&directory, "own.txt", "own\n");
        let own = test.commit(&directory, "the principal's own");
        git_in(
            &directory,
            &["cherry-pick", &first.to_string(), &work.to_string()],
        );
        let rebased = test.commit_id("HEAD^", &directory);
        assert_ne!(rebased, first);
        assert!(test.git.is_rebased_from(rebased, work).unwrap());
        assert!(test.git.is_rebased_from(test.main(), work).unwrap());
        assert!(!test.git.is_rebased_from(own, work).unwrap());
    }

    #[test]
    fn a_commit_not_merged_yet_is_on_the_branch_of_its_task() {
        let test = TestRepository::new();
        let (task, other) = (TaskId::from_bytes([1; 32]), TaskId::from_bytes([2; 32]));
        let commit = test.work(&crate::item_branch(task), "one.txt", "one\n");
        let on = |commit| test.git.task_with_commit(commit, [other, task]).unwrap();
        assert_eq!(on(commit), Some(task));
        assert_eq!(on(CommitId::Git(GitOid::from_bytes([7; 20]))), None);
    }
}
