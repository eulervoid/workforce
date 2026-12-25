use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::str::FromStr;
use std::sync::OnceLock;

use wf_core::id::TaskId;
use wf_core::session::{CommitId, GitOid};

use crate::diff;
use crate::landing::landed_ref;
use crate::transfer::Bridge;
use crate::{DirtyCheckout, MergeTree, Pager, Rebase, StoppedRebase, VcsError, Work, item_branch};

const MINIMUM_VERSION: (u32, u32) = (2, 38);

/// `LESS` for a `less` that stays open on a diff shorter than the screen: the principal's `less`
/// config, or git's default `FRX` when it is not set, followed by `-+F`, which undoes `F`
/// wherever it was set.
fn less_staying_open(less: Option<&str>) -> String {
    format!("{} -+F", less.unwrap_or("FRX"))
}

/// The revisions `git diff` compares to show `work`.
fn diff_revisions(work: &Work) -> Vec<String> {
    match work {
        Work::Unmerged { target, commit } => {
            vec![format!("refs/heads/{target}...{commit}")]
        }
        Work::Merged { merge, onto, .. } => {
            let before = onto.map_or_else(|| format!("{merge}^1"), |onto| onto.to_string());
            vec![before, merge.to_string()]
        }
    }
}

/// The arguments of `git diff` for `work` with the caller's `args`, as they are: the revisions,
/// then `args`. A bare repository has no working tree to tell a path from a revision by, so paths
/// follow `--` in `args`, as in `--diff-algorithm patience -- src/`; an option's separate value stays its value.
fn diff_arguments(work: &Work, args: &[String]) -> Vec<String> {
    let mut all = diff_revisions(work);
    all.extend(args.iter().cloned());
    all
}

/// Writes `git diff <arguments>`, run in `directory`, to the terminal, so git's pager and diff
/// settings apply as for `git diff`, except where `pager` says otherwise.
pub(crate) fn show_diff_in(
    directory: &Path,
    arguments: &[String],
    pager: Pager,
) -> Result<(), VcsError> {
    // The principal's environment stays as it is, so the pager, colors and locale are theirs.
    let mut command = git(directory)?;
    match pager {
        Pager::AsConfigured => {}
        Pager::StaysOpen => {
            let less = std::env::var("LESS").ok();
            command.env("LESS", less_staying_open(less.as_deref()));
        }
    }
    let status = command
        .arg("diff")
        .args(arguments)
        .status()
        .map_err(VcsError::Spawn)?;
    // `ctrl+c` in the pager ends git too, once the pager is left.
    let interrupted = status.signal() == Some(libc::SIGINT);
    if status.success() || interrupted {
        Ok(())
    } else {
        Err(VcsError::Git {
            command: format!("diff {}", arguments.join(" ")),
            stderr: format!("exited with {status}"),
        })
    }
}

/// A git repository, driven through the `git` command.
#[derive(Clone, Debug)]
pub struct GitCli {
    /// The main checkout.
    pub(crate) repository: PathBuf,
    /// The git directory the checkouts share, where the references are.
    pub(crate) git_directory: PathBuf,
}

/// Keeps git from reaching a remote, over the config of the repository. In a partial clone git
/// fetches an object it misses on its own, and the config names the programs it does that with
/// (`core.sshCommand`, an `ext::` URL).
pub(crate) const NO_TRANSPORT: (&str, &str) = ("GIT_ALLOW_PROTOCOL", "");

/// The events git runs hooks for: the sections of `git help hooks`, as of git 2.56. A newer git may
/// know more, which belong here too.
pub(crate) const HOOK_EVENTS: [&str; 28] = [
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

/// The one git that runs hooks from the config but does not know `hook.<event>.enabled`.
const HOOKS_TURNED_OFF_BY_NAME: (u32, u32) = (2, 54);

/// An environment variable that is always `false`, for `--config-env`, which takes a key with a
/// `=` in it, as `-c` does not.
const FALSE: (&str, &str) = ("WF_FALSE", "false");

/// `git` in `directory`, kept from running code that an agent could have put in the repository's
/// config: hooks, an fsmonitor and the program that verifies the signatures `git log` shows run
/// outside the agent's sandbox, with the privileges of whoever runs git. The principal's own hooks
/// do not run either, as one that fails would stop wf from moving a branch.
///
/// Hooks are turned off in each way git finds them:
/// * those in a directory, by a `core.hooksPath` without any;
/// * those in the config (`hook.<name>.event`, from git 2.54 on), by `hook.<event>.enabled=false`
///   for each of [`HOOK_EVENTS`]. Git 2.54 lacks that switch, so there each hook the config names
///   is turned off by `hook.<name>.enabled=false`. An older git ignores these settings.
///
/// Git does not hand these settings to the other side of a push to a local path: see
/// [`receive_pack`].
///
/// Nor does git run maintenance behind the caller's back (`gc --auto` after a porcelain command):
/// the daemon never packs or prunes the principal's repository itself.
pub(crate) fn git(directory: &Path) -> Result<Command, VcsError> {
    let mut command = plain_git();
    command
        .args(config_arguments(directory)?)
        .env(FALSE.0, FALSE.1)
        .current_dir(directory);
    Ok(command)
}

/// The `--receive-pack` of a push to the repository at `directory` on this machine, which has the
/// receiving side run with the settings of [`git`] as well. Not for the origin, whose hooks are its
/// own.
pub(crate) fn receive_pack(directory: &Path) -> Result<String, VcsError> {
    let mut words = vec!["git".to_string()];
    words.extend(config_arguments(directory)?);
    words.push("receive-pack".into());
    Ok(format!("{RECEIVE_PACK}{}", shell_words::join(words)))
}

const RECEIVE_PACK: &str = "--receive-pack=";

/// The settings of [`git`] for the repository at `directory`, as arguments.
fn config_arguments(directory: &Path) -> Result<Vec<String>, VcsError> {
    let mut arguments: Vec<String> = [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "log.showSignature=false",
        "gc.auto=0",
        "maintenance.auto=false",
    ]
    .into_iter()
    .map(String::from)
    .chain(HOOK_EVENTS.map(|event| format!("hook.{event}.enabled=false")))
    .flat_map(|setting| ["-c".to_string(), setting])
    .collect();
    if git_version()? == HOOKS_TURNED_OFF_BY_NAME {
        for name in configured_hooks(directory)? {
            arguments.push(format!("--config-env=hook.{name}.enabled={}", FALSE.0));
        }
    }
    Ok(arguments)
}

/// The names of the hooks in the config that git reads in `directory`.
fn configured_hooks(directory: &Path) -> Result<BTreeSet<String>, VcsError> {
    let listed = plain_git()
        .args(["config", "--null", "--name-only", "--get-regexp"])
        .arg(r"^hook\..*\.event$")
        .current_dir(directory)
        .output()
        .map_err(VcsError::Spawn)?;
    // It fails when there is none, and on a config git cannot read, over which the command that is
    // to run fails itself.
    Ok(String::from_utf8_lossy(&listed.stdout)
        .split('\0')
        .filter_map(|key| key.strip_prefix("hook.")?.strip_suffix(".event"))
        .map(String::from)
        .collect())
}

/// `git` on the repository of the directory it runs in, with nothing turned off: only for what
/// runs no hook.
fn plain_git() -> Command {
    let mut command = Command::new("git");
    // A repository the caller's environment points at would win over the one asked for.
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    // A session's `commit.gpgsign=false` would win over the signing of a test repository.
    #[cfg(any(test, feature = "testing"))]
    command.env_remove(crate::CONFIG_COUNT);
    inherit_only_stdio(&mut command);
    command
}

/// Has `command` inherit no descriptor beyond stdin, stdout and stderr. On macOS std creates
/// pipes and sockets close-on-exec in two steps, as there is no `pipe2`; git spawned on one
/// thread in between inherits what another thread opened, and holds a pipe some other process
/// reads from open until it exits.
pub(crate) fn inherit_only_stdio(command: &mut Command) {
    // SAFETY: setting close-on-exec only calls functions that are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            close_fds::set_fds_cloexec(3, &[]);
            Ok(())
        });
    }
}

/// What `git` said, for commands whose failure is an answer and not an error.
pub(crate) struct Finished {
    /// The arguments git ran with, to say which command failed.
    command: String,
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl Finished {
    /// The output of git, or the error of the command if it failed.
    pub(crate) fn ok(self) -> Result<String, VcsError> {
        if self.success {
            Ok(self.stdout)
        } else {
            Err(self.error())
        }
    }

    /// The error of a command that failed to reach the origin.
    pub(crate) fn origin_error(self) -> VcsError {
        VcsError::Origin {
            command: self.command,
            stderr: self.stderr.trim().to_string(),
        }
    }

    /// The error of the command, whether or not it failed.
    pub(crate) fn error(self) -> VcsError {
        VcsError::Git {
            command: self.command,
            stderr: self.stderr.trim().to_string(),
        }
    }
}

/// Runs git in `directory` with `environment` set on top. Everything that runs git comes
/// through here, so that all of it runs the same way.
pub(crate) fn spawn<I, S>(
    directory: &Path,
    environment: &[(&str, &str)],
    args: I,
) -> Result<Finished, VcsError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<S> = args.into_iter().collect();
    let child = piped(directory, environment, &args)?
        .spawn()
        .map_err(VcsError::Spawn)?;
    finished(child, &args)
}

/// `git` with `args`, its output piped, as [`spawn`] runs it.
fn piped<S: AsRef<OsStr>>(
    directory: &Path,
    environment: &[(&str, &str)],
    args: &[S],
) -> Result<Command, VcsError> {
    use std::process::Stdio;
    let mut command = git(directory)?;
    command
        .args(args)
        .envs(environment.iter().copied())
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

/// Waits for `child`, which runs git with `args`, and reads what it said.
fn finished<S: AsRef<OsStr>>(child: Child, args: &[S]) -> Result<Finished, VcsError> {
    let output = child.wait_with_output().map_err(VcsError::Spawn)?;
    Ok(Finished {
        command: describe(args),
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// The descriptor number a command run by git finds the bridge on: the one descriptor, beside
/// stdin, stdout and stderr, that git is run with.
pub const BRIDGE_DESCRIPTOR: std::os::fd::RawFd = 3;

/// Has `command` start with `source` as descriptor [`BRIDGE_DESCRIPTOR`], open on exec. `source`
/// must stay open until `command` is spawned. When `source` already is that descriptor, `dup2`
/// would leave it close-on-exec, so the flag is cleared instead.
pub fn inherit_as_bridge(command: &mut Command, source: std::os::fd::RawFd) {
    // SAFETY: only async-signal-safe functions are called.
    unsafe {
        command.pre_exec(move || {
            if source == BRIDGE_DESCRIPTOR {
                let flags = libc::fcntl(source, libc::F_GETFD);
                if flags < 0 || libc::fcntl(source, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(source, BRIDGE_DESCRIPTOR) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Like [`spawn`], with the descriptor of `bridge` as descriptor [`BRIDGE_DESCRIPTOR`] of git and so
/// of what git runs, and stopped as `bridge` says. Nothing else can reach the descriptor, as no path
/// leads to it. This process closes its copy once git is started.
pub(crate) fn spawn_with_bridge<S: AsRef<OsStr>>(
    directory: &Path,
    args: &[S],
    bridge: Bridge,
) -> Result<Finished, VcsError> {
    use std::os::fd::AsRawFd;
    let mut command = piped(directory, &[], args)?;
    if let Some(descriptor) = &bridge.descriptor {
        // It runs after the closing of every descriptor above 2 on exec, so the one it makes is
        // the only one git inherits.
        inherit_as_bridge(&mut command, descriptor.as_raw_fd());
    }
    let child = bridge
        .stoppable
        .start(&mut command)
        .map_err(VcsError::Spawn)?;
    drop(bridge.descriptor);
    let finished = finished(child, args);
    bridge.stoppable.ended();
    finished
}

/// Like [`spawn`], with `input` on the standard input of git.
pub(crate) fn spawn_with_input<I, S>(
    directory: &Path,
    environment: &[(&str, &str)],
    args: I,
    input: String,
) -> Result<Finished, VcsError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::io::Write;
    use std::process::Stdio;
    let args: Vec<S> = args.into_iter().collect();
    let mut child = git(directory)?
        .args(&args)
        .envs(environment.iter().copied())
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(VcsError::Spawn)?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // Written beside the reading, so that neither side fills a pipe the other waits on.
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output().map_err(VcsError::Spawn)?;
    let _ = writer.join();
    Ok(Finished {
        command: describe(&args),
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// The arguments of a command as one line, without what only sets how it runs: the config before it
/// (`-c`, `--config-env`) and [`receive_pack`].
fn describe<S: AsRef<OsStr>>(args: &[S]) -> String {
    let mut words = args.iter().map(|arg| arg.as_ref().to_string_lossy());
    let mut described = Vec::new();
    while let Some(word) = words.next() {
        if matches!(word.as_ref(), "-c" | "--config-env") && described.is_empty() {
            words.next();
        } else if !word.starts_with(RECEIVE_PACK) {
            described.push(word);
        }
    }
    described.join(" ")
}

/// The version of git, asked for once per process; an error if it is older than wf needs.
fn git_version() -> Result<(u32, u32), VcsError> {
    static VERSION: OnceLock<(u32, u32)> = OnceLock::new();
    if let Some(version) = VERSION.get() {
        return Ok(*version);
    }
    let output = plain_git()
        .arg("--version")
        .output()
        .map_err(VcsError::Spawn)?;
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    let found = text
        .strip_prefix("git version ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or(text);
    let mut numbers = found.split('.').map(|part| part.parse::<u32>());
    let (Some(Ok(major)), Some(Ok(minor))) = (numbers.next(), numbers.next()) else {
        return Err(VcsError::UnexpectedOutput {
            command: "--version".into(),
            output: text.into(),
        });
    };
    let version = (major, minor);
    if version < MINIMUM_VERSION {
        return Err(VcsError::TooOld {
            found: found.into(),
        });
    }
    Ok(*VERSION.get_or_init(|| version))
}

/// What `command` printed as a `T`.
fn parse_output<T: FromStr>(command: &str, output: &str) -> Result<T, VcsError> {
    output
        .trim()
        .parse()
        .map_err(|_| VcsError::UnexpectedOutput {
            command: command.into(),
            output: output.trim().into(),
        })
}

impl GitCli {
    /// Opens the repository that contains `directory`.
    pub fn open(directory: &Path) -> Result<Self, VcsError> {
        // Whichever worktree `directory` is in, the first one listed is the main checkout, which
        // stays, wherever its git directory is.
        let listing = spawn(directory, &[], ["worktree", "list", "--porcelain", "-z"])?;
        if !listing.success {
            return Err(VcsError::NotARepository(directory.to_path_buf()));
        }
        let main = parse_worktrees(&listing.stdout).into_iter().next();
        let Some(Worktree {
            path: repository, ..
        }) = main
        else {
            return Err(VcsError::UnexpectedOutput {
                command: listing.command,
                output: listing.stdout,
            });
        };
        let common = spawn(
            directory,
            &[],
            ["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?
        .ok()?;
        Ok(Self {
            repository,
            git_directory: PathBuf::from(common.trim()),
        })
    }

    /// Where git keeps the objects and the worktrees of the repository.
    pub fn git_directory(&self) -> &Path {
        &self.git_directory
    }

    pub fn repository(&self) -> &Path {
        &self.repository
    }

    /// The top of the checkout that contains `directory`: the main checkout or a worktree.
    pub fn checkout_root(directory: &Path) -> Result<PathBuf, VcsError> {
        let top = spawn(directory, &[], ["rev-parse", "--show-toplevel"])?;
        if !top.success {
            return Err(VcsError::NotARepository(directory.to_path_buf()));
        }
        Ok(PathBuf::from(top.stdout.trim()))
    }

    /// Runs git in `directory` with `environment` set on top.
    pub(crate) fn run<I, S>(
        &self,
        directory: &Path,
        environment: &[(&str, &str)],
        args: I,
    ) -> Result<Finished, VcsError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        spawn(directory, environment, args)
    }

    /// Whether the git config asks for commits to be signed (`commit.gpgsign`).
    pub(crate) fn signs_commits(&self) -> Result<bool, VcsError> {
        let configured = self.run(
            &self.repository,
            &[],
            ["config", "--type=bool", "--get", "commit.gpgsign"],
        )?;
        Ok(configured.success && configured.stdout.trim() == "true")
    }

    pub(crate) fn oid(&self, command: &str, text: &str) -> Result<CommitId, VcsError> {
        parse_output(command, text).map(CommitId::Git)
    }

    pub(crate) fn branch_exists(&self, branch: &str) -> Result<bool, VcsError> {
        let reference = format!("refs/heads/{branch}");
        let found = self.run(
            &self.repository,
            &[],
            ["rev-parse", "--verify", "--quiet", &reference],
        )?;
        Ok(found.success)
    }

    /// The worktrees of the repository: where each is and which branch it has checked out.
    fn worktrees(&self) -> Result<Vec<Worktree>, VcsError> {
        let listing = self
            .run(
                &self.repository,
                &[],
                ["worktree", "list", "--porcelain", "-z"],
            )?
            .ok()?;
        Ok(parse_worktrees(&listing))
    }

    /// The tracked files edited in `directory`. Untracked files do not count, such as the marker
    /// `wf init` leaves: git itself refuses to overwrite one, and nothing else is at risk.
    fn changed_paths(&self, directory: &Path) -> Result<Vec<String>, VcsError> {
        let status = self
            .run(
                directory,
                &[],
                ["status", "--porcelain", "-z", "--untracked-files=no"],
            )?
            .ok()?;
        // Each entry is `XY path`; a rename or copy is followed by the path it came from.
        let mut entries = status.split('\0').filter(|entry| !entry.is_empty());
        let mut paths = Vec::new();
        while let Some(entry) = entries.next() {
            let (Some(code), Some(path)) = (entry.get(..2), entry.get(3..)) else {
                return Err(VcsError::UnexpectedOutput {
                    command: "status --porcelain -z".into(),
                    output: status.clone(),
                });
            };
            if code.contains(['R', 'C']) {
                entries.next();
            }
            paths.push(path.to_string());
        }
        Ok(paths)
    }

    fn is_clean(&self, directory: &Path) -> Result<bool, VcsError> {
        Ok(self.changed_paths(directory)?.is_empty())
    }

    /// Moves the branch `target` from `from` to `commit`, forward or not, unless something moved
    /// it meanwhile: where the log says the target is. Returns whether it moved.
    pub fn move_target(
        &self,
        target: &str,
        from: CommitId,
        commit: CommitId,
    ) -> Result<bool, VcsError> {
        self.move_branch(target, Some(from), commit)
    }

    /// Makes the branch `target` at `commit`, unless it is there by now. Returns whether it made it.
    pub fn create_target(&self, target: &str, commit: CommitId) -> Result<bool, VcsError> {
        self.move_branch(target, None, commit)
    }

    /// The commit `revision` names in this repository (a hash, a prefix of one, a branch), `None`
    /// when it names none.
    pub fn find_commit(&self, revision: &str) -> Result<Option<CommitId>, VcsError> {
        let revision = format!("{revision}^{{commit}}");
        let found = self.run(
            &self.repository,
            &[NO_TRANSPORT],
            [
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &revision,
            ],
        )?;
        if !found.success {
            return Ok(None);
        }
        self.oid("rev-parse", &found.stdout).map(Some)
    }

    /// Whether `commit`, in `directory`, has one of `chain`, the commits the target was at, that
    /// `onto` lacks: it was begun on a history of the target that a rewrite replaced.
    fn left_behind(
        &self,
        directory: &Path,
        commit: &str,
        onto: &str,
        chain: &BTreeSet<CommitId>,
    ) -> Result<bool, VcsError> {
        if chain.is_empty() {
            return Ok(false);
        }
        let listed = self
            .run(directory, &[], ["rev-list", commit, "--not", onto])?
            .ok()?;
        for line in listed.lines() {
            if chain.contains(&self.oid("rev-list", line)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The best common ancestor of `one` and `other`, `None` for unrelated histories.
    pub fn merge_base(&self, one: CommitId, other: CommitId) -> Result<Option<CommitId>, VcsError> {
        let found = self.run(
            &self.repository,
            &[],
            ["merge-base", &one.to_string(), &other.to_string()],
        )?;
        // Exit status 1 without output: no common ancestor.
        if !found.success && found.stdout.trim().is_empty() && found.stderr.trim().is_empty() {
            return Ok(None);
        }
        let output = found.ok()?;
        self.oid("merge-base", &output).map(Some)
    }

    /// `commit` as merged work when the branch `target` has it already; `None` when it does not,
    /// or when there is no such branch.
    pub fn landed_work(&self, commit: CommitId, target: &str) -> Result<Option<Work>, VcsError> {
        let head = match self.branch_head(target) {
            Ok(head) => head,
            Err(VcsError::NoBranch(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let merge = self.landed(commit, head)?;
        Ok(merge.map(|merge| Work::Merged {
            merge,
            onto: None,
            commit,
        }))
    }

    /// The commit that brought `commit` into `head`, when it is there already: the merge with
    /// `commit` as a parent, `commit` itself when it came in without a merge, or the last of the
    /// commits it was squashed or replayed into.
    fn landed(&self, commit: CommitId, head: CommitId) -> Result<Option<CommitId>, VcsError> {
        if !self.is_ancestor(commit, head)? {
            return Ok(match self.find_commit(&landed_ref(commit))? {
                Some(landed) if self.is_ancestor(landed, head)? => Some(landed),
                Some(_) | None => None,
            });
        }
        let (commit, head) = (commit.to_string(), head.to_string());
        let range = format!("{commit}..{head}");
        let listed = self
            .run(
                &self.repository,
                &[],
                [
                    "rev-list",
                    "--first-parent",
                    "--ancestry-path",
                    "--parents",
                    &range,
                ],
            )?
            .ok()?;
        // Oldest first-parent commit after `commit`: when its first parent is `commit`, the
        // target fast-forwarded over it; otherwise it is the merge that brought `commit` in.
        let merge = listed.lines().next_back().and_then(|line| {
            let mut ids = line.split_whitespace();
            let oldest = ids.next()?;
            (ids.next() != Some(commit.as_str())).then_some(oldest)
        });
        self.oid("rev-list", merge.unwrap_or(&commit)).map(Some)
    }
}

struct Worktree {
    path: PathBuf,
}

/// The worktrees in the output of `git worktree list --porcelain -z`: NUL ends each attribute
/// and an empty one ends each worktree, and paths come as they are.
fn parse_worktrees(listing: &str) -> Vec<Worktree> {
    let mut worktrees = Vec::new();
    let mut path = None;
    for attribute in listing.split('\0') {
        if let Some(found) = attribute.strip_prefix("worktree ") {
            path = Some(PathBuf::from(found));
        } else if attribute.is_empty()
            && let Some(path) = path.take()
        {
            worktrees.push(Worktree { path });
        }
    }
    worktrees
}

/// Git lists worktrees by their real path, so a path through a symbolic link has to be resolved.
fn same_path(left: &Path, right: &Path) -> bool {
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    resolve(left) == resolve(right)
}

impl GitCli {
    /// Makes the worktree at `path` hold the files of `tree`, a tree or a commit, and nothing
    /// else: tracked files are reset and untracked ones removed. Ignored files, such as build
    /// output, stay. A commit is checked out with HEAD detached at it. The worktree is made,
    /// detached, when it is not there yet.
    pub fn check_out_tree(&self, path: &Path, tree: GitOid) -> Result<(), VcsError> {
        // Prune first, so a worktree whose directory was deleted is made again.
        self.prune_worktrees()?;
        let exists = self
            .worktrees()?
            .iter()
            .any(|worktree| same_path(&worktree.path, path));
        if !exists {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // The files come from the checkout below, which knows whether `tree` is a commit.
            let words = ["worktree", "add", "--detach", "--no-checkout"].map(OsStr::new);
            let args = words.into_iter().chain([path.as_os_str()]);
            self.run(&self.repository, &[], args)?.ok()?;
        }
        let tree = tree.to_string();
        let kind = self
            .run(&self.repository, &[], ["cat-file", "-t", &tree])?
            .ok()?;
        if kind.trim() == "commit" {
            // HEAD names the commit, so `git describe` and `git status` see it too.
            let args = ["checkout", "--quiet", "--detach", "--force", &tree];
            self.run(path, &[], args)?.ok()?;
        } else {
            // A bare tree has no commit for HEAD to name; only the index and files change.
            self.run(path, &[], ["read-tree", "-u", "--reset", &tree])?
                .ok()?;
        }
        self.run(path, &[], ["clean", "-ffd", "--quiet"])?.ok()?;
        Ok(())
    }

    /// Forgets the worktrees whose directories are gone.
    pub fn prune_worktrees(&self) -> Result<(), VcsError> {
        self.run(&self.repository, &[], ["worktree", "prune"])?
            .ok()?;
        Ok(())
    }

    /// Deletes `branch`; a branch that is not there is already gone.
    pub fn delete_branch(&self, branch: &str) -> Result<(), VcsError> {
        if !self.branch_exists(branch)? {
            return Ok(());
        }
        self.run(&self.repository, &[], ["branch", "-D", branch])?
            .ok()?;
        Ok(())
    }

    /// Renames `from` to `to`; a branch that is not there is left alone.
    pub fn rename_branch(&self, from: &str, to: &str) -> Result<(), VcsError> {
        if !self.branch_exists(from)? {
            return Ok(());
        }
        self.run(&self.repository, &[], ["branch", "-m", from, to])?
            .ok()?;
        Ok(())
    }

    /// The commit a branch points at.
    pub fn branch_head(&self, branch: &str) -> Result<CommitId, VcsError> {
        let found = self.run(
            &self.repository,
            &[],
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
        )?;
        if !found.success {
            return Err(VcsError::NoBranch(branch.into()));
        }
        self.oid("rev-parse", &found.stdout)
    }

    /// Where `branch` points, read from the files of the references without git, so cheap enough
    /// to look often. `None` when the files do not tell: the branch may still be there, so ask
    /// [`GitCli::branch_head`].
    pub fn branch_head_from_files(&self, branch: &str) -> Option<CommitId> {
        crate::agent_repository::read_branch_head(&self.git_directory, branch)
    }

    /// The unmerged work on the branch of `item`, compared against `target`; `None` when this
    /// repository has no branch of the item.
    pub fn branch_work(&self, item: TaskId, target: &str) -> Result<Option<Work>, VcsError> {
        match self.branch_head(&item_branch(item)) {
            Ok(commit) => Ok(Some(Work::Unmerged {
                target: target.to_string(),
                commit,
            })),
            Err(VcsError::NoBranch(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The e-mail addresses the history gives to whoever has the repository, in lowercase: those of
    /// the authors, committers and co-authors on every branch, and the one new commits get.
    pub fn author_emails(&self) -> Result<BTreeSet<String>, VcsError> {
        let history = self
            .run(
                &self.repository,
                &[],
                [
                    "log",
                    "--all",
                    "--format=<%ae>%n<%ce>%n%(trailers:key=Co-authored-by,valueonly)",
                ],
            )?
            .ok()?;
        let configured = self.run(&self.repository, &[], ["config", "--get", "user.email"])?;
        let in_history = history
            .lines()
            .filter_map(|line| Some(line.rsplit_once('<')?.1.split_once('>')?.0));
        Ok(in_history
            .chain(configured.stdout.lines())
            .map(|email| email.trim().to_lowercase())
            .filter(|email| !email.is_empty())
            .collect())
    }

    /// How many commits `commit` has that `target` does not.
    pub fn commits_ahead(&self, target: &str, commit: CommitId) -> Result<usize, VcsError> {
        let range = format!("refs/heads/{target}..{commit}");
        let output = self
            .run(&self.repository, &[], ["rev-list", "--count", &range])?
            .ok()?;
        parse_output("rev-list --count", &output)
    }

    /// What `work` changes, as [`Work`] says, with `args` added to `git diff`, such as `--stat`
    /// or `--diff-algorithm patience -- src/`.
    pub fn diff(&self, work: &Work, args: &[String]) -> Result<String, VcsError> {
        let arguments = diff_arguments(work, args);
        self.run(
            &self.repository,
            &[],
            ["diff"]
                .into_iter()
                .chain(arguments.iter().map(String::as_str)),
        )?
        .ok()
    }

    /// The same diff, written to the terminal by git itself, so its pager and diff settings
    /// apply as for `git diff`, except where `pager` says otherwise.
    pub fn show_diff(&self, work: &Work, args: &[String], pager: Pager) -> Result<(), VcsError> {
        show_diff_in(&self.repository, &diff_arguments(work, args), pager)
    }

    /// Checks `commit` out, detached, in the main checkout, which has to be clean. A commit the
    /// checkout does not have yet is fetched from the remote `wf`, wf's bare repository, by its id,
    /// as the branch of its item may be gone.
    pub fn checkout_detached(&self, commit: CommitId) -> Result<(), VcsError> {
        if !self.is_clean(&self.repository)? {
            return Err(VcsError::DirtyCheckout(self.repository.clone()));
        }
        let revision = format!("{commit}^{{commit}}");
        let has_commit = self
            .run(
                &self.repository,
                &[],
                ["rev-parse", "--verify", "--quiet", &revision],
            )?
            .success;
        if !has_commit {
            let remote = crate::REMOTE;
            let known = self.run(&self.repository, &[], ["remote", "get-url", remote])?;
            if !known.success {
                return Err(VcsError::NoRemote(self.repository.clone()));
            }
            // Version 2 of git's protocol serves a commit whatever reaches it.
            let args = [
                "-c",
                "protocol.version=2",
                "fetch",
                "--quiet",
                "--no-tags",
                remote,
                &commit.to_string(),
            ];
            self.run(&self.repository, &[], args)?.ok()?;
        }
        let args = ["checkout", "--quiet", "--detach", &commit.to_string()];
        self.run(&self.repository, &[], args)?.ok()?;
        Ok(())
    }

    /// Goes back to what the main checkout had before the last checkout: `git checkout -`.
    pub fn checkout_previous(&self) -> Result<(), VcsError> {
        if self.find_commit("@{-1}")?.is_none() {
            return Err(VcsError::NoPreviousCheckout(self.repository.clone()));
        }
        if !self.is_clean(&self.repository)? {
            return Err(VcsError::DirtyCheckout(self.repository.clone()));
        }
        self.run(&self.repository, &[], ["checkout", "--quiet", "-"])?
            .ok()?;
        Ok(())
    }

    /// What merging `commit` into `target` makes, without committing it or moving `target`.
    /// `chain` holds the commits the target was at, as the log says ([`State::chain_commits`]).
    ///
    /// [`State::chain_commits`]: wf_core::state::State::chain_commits
    pub fn merge_tree(
        &self,
        target: &str,
        commit: CommitId,
        chain: &BTreeSet<CommitId>,
    ) -> Result<MergeTree, VcsError> {
        let base = self.branch_head(target)?;
        // Merged already, by a merge whose event was never written: merging again would only add
        // an empty merge commit.
        if let Some(landed) = self.landed(commit, base)? {
            return Ok(MergeTree::Landed { commit: landed });
        }
        // Merged, it would bring back the history the rewrite replaced.
        if self.left_behind(
            &self.repository,
            &commit.to_string(),
            &base.to_string(),
            chain,
        )? {
            return Ok(MergeTree::Rewritten);
        }
        let merged = self.run(
            &self.repository,
            &[],
            [
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                &base.to_string(),
                &commit.to_string(),
            ],
        )?;
        // With `-z` every field ends in NUL and paths come as they are, not C-quoted: the tree,
        // the conflicted paths, an empty field, then the informational messages.
        let mut fields = merged.stdout.split('\0');
        let tree = fields.next().unwrap_or_default();
        if merged.success {
            let tree = parse_output("merge-tree --write-tree", tree)?;
            return Ok(MergeTree::Clean {
                base,
                tree,
                head: commit,
            });
        }
        // A failure that names no tree is git failing, not a conflict.
        if tree.trim().is_empty() {
            return match self.merge_base(base, commit)? {
                Some(_) => Err(merged.error()),
                None => Ok(MergeTree::Rewritten),
            };
        }
        let paths = fields
            .take_while(|field| !field.is_empty())
            .map(str::to_string)
            .collect();
        Ok(MergeTree::Conflict { paths })
    }

    /// The tree of `commit`.
    pub fn tree_of(&self, commit: CommitId) -> Result<GitOid, VcsError> {
        let revision = format!("{commit}^{{tree}}");
        let output = self
            .run(&self.repository, &[], ["rev-parse", "--verify", &revision])?
            .ok()?;
        parse_output("rev-parse", &output)
    }

    /// Rebases the branch checked out here onto the commit `onto`, the rewritten commits signed as
    /// the git config says and committed by whoever the environment names. A rebase stopped
    /// earlier is not begun again: the conflicting files are staged once they are resolved, and
    /// the rebase goes on. A text file with content from both sides is resolved when no conflict
    /// markers are left in it; any other conflict (binary, or a file one side deleted) only when
    /// the index says so, that is, when whoever works there has staged the outcome with `git add`
    /// or `git rm`.
    ///
    /// `chain` holds the commits the target was at, as the log says: a branch that has one `onto`
    /// lacks is not rebased, nor one with no history in common with `onto`.
    pub fn rebase(&self, onto: CommitId, chain: &BTreeSet<CommitId>) -> Result<Rebase, VcsError> {
        // The git config the session was given in its environment (how its commits are signed)
        // is the agent's own, so the rewritten commits are made the way its commits are.
        let session_config = std::env::vars()
            .filter(|(name, _)| {
                name == crate::CONFIG_COUNT
                    || name.starts_with(crate::CONFIG_KEY)
                    || name.starts_with(crate::CONFIG_VALUE)
            })
            .collect();
        self.rebase_with(onto, chain, session_config)
    }

    fn rebase_with(
        &self,
        onto: CommitId,
        chain: &BTreeSet<CommitId>,
        session_config: Vec<(String, String)>,
    ) -> Result<Rebase, VcsError> {
        let directory = self.repository.as_path();
        let mut args = Vec::new();
        match self.stopped_rebase(directory)? {
            StoppedRebase::Conflict { .. } | StoppedRebase::Stopped => {
                let unresolved: Vec<String> = self
                    .conflicts(directory)?
                    .into_iter()
                    .filter(|conflict| !conflict.is_resolved_in(directory))
                    .map(|conflict| conflict.path)
                    .collect();
                if !unresolved.is_empty() {
                    return Ok(Rebase::Conflict { paths: unresolved });
                }
                self.run(directory, &[], ["add", "--update"])?.ok()?;
                args.extend(["rebase", "--continue"].map(str::to_string));
            }
            StoppedRebase::NotStopped => {
                let onto = onto.to_string();
                let contained = self.run(
                    directory,
                    &[],
                    ["merge-base", "--is-ancestor", onto.as_str(), "HEAD"],
                )?;
                if contained.success {
                    return Ok(Rebase::UpToDate);
                }
                // Replayed, the history the rewrite replaced would come back with the work.
                if self.left_behind(directory, "HEAD", onto.as_str(), chain)? {
                    return Ok(Rebase::Rewritten);
                }
                let shared = self.run(directory, &[], ["merge-base", onto.as_str(), "HEAD"])?;
                // Exit status 1 without output: no common ancestor. Anything else is an error, a
                // missing object for one.
                if !shared.success
                    && shared.stdout.trim().is_empty()
                    && shared.stderr.trim().is_empty()
                {
                    return Ok(Rebase::Rewritten);
                }
                shared.ok()?;
                let paths = self.changed_paths(directory)?;
                if !paths.is_empty() {
                    return Ok(Rebase::DirtyCheckout(DirtyCheckout {
                        directory: directory.to_path_buf(),
                        paths,
                    }));
                }
                args.extend(
                    [
                        "rebase",
                        // The apply backend, which a principal's config may choose, leaves
                        // `rebase-apply` and conflicts that read differently.
                        "--merge",
                        "--no-autosquash",
                        "--no-autostash",
                        "--no-update-refs",
                        &onto,
                    ]
                    .map(str::to_string),
                );
            }
        }
        // The editor would open for the message of a commit whose conflicts were resolved.
        let mut environment: Vec<(&str, &str)> = session_config
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        environment.push(("GIT_EDITOR", "true"));
        let rebased = self.run(directory, &environment, &args)?;
        if rebased.success {
            return Ok(Rebase::Rebased);
        }
        match self.stopped_rebase(directory)? {
            StoppedRebase::Conflict { paths } => Ok(Rebase::Conflict { paths }),
            // Git refused before it began, or stopped for something other than a conflict.
            StoppedRebase::Stopped | StoppedRebase::NotStopped => Err(rebased.error()),
        }
    }

    /// Whether a rebase is stopped in `directory`, and at which files.
    pub fn stopped_rebase(&self, directory: &Path) -> Result<StoppedRebase, VcsError> {
        let mut stopped = false;
        for state in ["rebase-merge", "rebase-apply"] {
            let args = ["rev-parse", "--path-format=absolute", "--git-path", state];
            let state_directory = self.run(directory, &[], args)?.ok()?;
            stopped |= Path::new(state_directory.trim()).is_dir();
        }
        if !stopped {
            return Ok(StoppedRebase::NotStopped);
        }
        let paths: Vec<String> = self
            .conflicts(directory)?
            .into_iter()
            .map(|conflict| conflict.path)
            .collect();
        Ok(if paths.is_empty() {
            StoppedRebase::Stopped
        } else {
            StoppedRebase::Conflict { paths }
        })
    }

    /// Whether `work` has commits of its own: merged work has; unmerged work once its commit is
    /// ahead of the target, which a branch just started is not.
    pub fn has_commits(&self, work: &Work) -> Result<bool, VcsError> {
        match work {
            Work::Unmerged { target, commit } => Ok(self.commits_ahead(target, *commit)? > 0),
            Work::Merged { .. } => Ok(true),
        }
    }

    /// The same diff as data: the files it changes, their hunks and their lines, whatever the
    /// git config says about how a diff looks.
    pub fn file_diffs(&self, work: &Work) -> Result<Vec<diff::FileDiff>, VcsError> {
        Ok(diff::parse(&self.parseable_diff(work)?))
    }

    /// What `work` changes in the form [`diff::parse`] reads, whatever the git config says, which
    /// is what a device sends another that shows the diff as data.
    pub fn parseable_diff(&self, work: &Work) -> Result<String, VcsError> {
        let args = diff::ARGS.map(String::from);
        self.diff(work, &args)
    }

    /// What `commit` changes from `base`, `<base> <commit>`, in the form [`diff::parse`] reads.
    pub fn parseable_diff_between(
        &self,
        base: CommitId,
        commit: CommitId,
    ) -> Result<String, VcsError> {
        let (base, commit) = (base.to_string(), commit.to_string());
        self.run(
            &self.repository,
            &[],
            ["diff", &base, &commit].into_iter().chain(diff::ARGS),
        )?
        .ok()
    }
}

/// A file the index still has unmerged, with the sides the rebase could not combine.
struct Conflict {
    path: String,
    /// The target has a version of the file (index stage 2).
    in_target: bool,
    /// The rebased commit has a version of the file (index stage 3). When only one of the two
    /// has, the other deleted it.
    in_commit: bool,
}

impl Conflict {
    /// Whether the file in `directory` is resolved though the index still has it unmerged. Only a
    /// text file with both sides is: git leaves markers in it, and once they are gone it has been
    /// edited. A binary file or a file one side deleted holds no markers either way, so its
    /// content says nothing; it is resolved when it is staged, and then it is not unmerged.
    fn is_resolved_in(&self, directory: &Path) -> bool {
        if !(self.in_target && self.in_commit) {
            return false;
        }
        match std::fs::read(directory.join(&self.path)) {
            Ok(text) => !text.contains(&0) && !has_conflict_markers(&text),
            Err(_) => false,
        }
    }
}

/// Whether `text` has the lines git marks a conflict with.
fn has_conflict_markers(text: &[u8]) -> bool {
    text.split(|byte| *byte == b'\n')
        .any(|line| line.starts_with(b"<<<<<<<") || line.starts_with(b">>>>>>>"))
}

impl GitCli {
    /// The files the index has unmerged in `directory`, relative to it.
    fn conflicts(&self, directory: &Path) -> Result<Vec<Conflict>, VcsError> {
        let listing = self
            .run(directory, &[], ["ls-files", "--unmerged", "-z"])?
            .ok()?;
        // Each entry reads `<mode> <object> <stage>\t<path>`: stage 2 is the target's version,
        // stage 3 the rebased commit's.
        let mut conflicts: Vec<Conflict> = Vec::new();
        for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
            let Some((meta, path)) = entry.split_once('\t') else {
                return Err(VcsError::UnexpectedOutput {
                    command: "ls-files".into(),
                    output: entry.into(),
                });
            };
            let stage = meta.rsplit(' ').next().unwrap_or_default();
            if conflicts.last().is_none_or(|last| last.path != path) {
                conflicts.push(Conflict {
                    path: path.to_string(),
                    in_target: false,
                    in_commit: false,
                });
            }
            let last = conflicts.last_mut().expect("pushed above");
            last.in_target |= stage == "2";
            last.in_commit |= stage == "3";
        }
        Ok(conflicts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestRepository as TestRepo, git_in};
    use crate::{
        CommitSigning, Import, ImportMode, Landing, MergeOutcome, agent_branch_head,
        remove_agent_repository,
    };

    impl GitCli {
        /// A rebase without the git config of this process's environment, which a test run in a
        /// session has.
        fn rebase_plain(&self, onto: CommitId) -> Result<Rebase, VcsError> {
            self.rebase_with(onto, &BTreeSet::new(), Vec::new())
        }
    }

    /// Merges `commit` into `target` with a merge commit that has both as parents, signed as
    /// `signing` says.
    impl GitCli {
        fn merge(
            &self,
            target: &str,
            commit: CommitId,
            message: &str,
            signing: &CommitSigning,
        ) -> Result<MergeOutcome, VcsError> {
            match self.merge_tree(target, commit, &BTreeSet::new())? {
                MergeTree::Landed { commit } => Ok(MergeOutcome::Merged { commit }),
                MergeTree::Conflict { paths } => Ok(MergeOutcome::Conflict { paths }),
                MergeTree::Rewritten => unreachable!("the tests merge related histories"),
                MergeTree::Clean { base, tree, head } => {
                    let landing = Landing::Merge {
                        message: message.into(),
                    };
                    self.land(target, base, tree, head, commit, &landing, signing)
                }
            }
        }
    }

    #[test]
    fn a_branch_head_read_from_the_files_is_where_git_says() {
        let repository = crate::testing::TestRepository::new();
        let git = GitCli::open(&repository.directory()).unwrap();
        let work = repository.work("work", "work.txt", "x\n");
        assert_eq!(git.branch_head_from_files("work"), Some(work));

        crate::testing::git_in(&repository.directory(), &["pack-refs", "--all"]);
        assert_eq!(git.branch_head_from_files("work"), Some(work));
        assert_eq!(git.branch_head_from_files("main"), Some(repository.main()));
        let worktree = repository.worktree_path("work");
        repository.write(&worktree, "more.txt", "x\n");
        let moved = repository.commit(&worktree, "more");
        assert_eq!(
            git.branch_head_from_files("work"),
            Some(moved),
            "the loose reference wins"
        );

        assert_eq!(git.branch_head_from_files("missing"), None);
        crate::testing::git_in(
            &repository.directory(),
            &["symbolic-ref", "refs/heads/alias", "refs/heads/work"],
        );
        assert_eq!(git.branch_head_from_files("alias"), None, "not read");
        assert_eq!(git.branch_head("alias").unwrap(), moved);
    }

    #[test]
    fn author_emails_are_those_of_every_branch_and_the_configured_one() {
        let repository = TestRepo::new();
        let directory = repository.directory();
        git_in(&directory, &["checkout", "--quiet", "-b", "other"]);
        git_in(
            &directory,
            &[
                "-c",
                "user.email=committer@example.com",
                "commit",
                "--quiet",
                "--allow-empty",
                "--author=An Author <Author@Example.com>",
                "-m",
                "work\n\nThanks to mentioned@example.com",
                "-m",
                "Co-authored-by: Another <co-author@example.com>",
            ],
        );
        git_in(&directory, &["checkout", "--quiet", "main"]);
        git_in(&directory, &["config", "user.email", "new@example.com"]);

        assert_eq!(
            repository.git.author_emails().unwrap(),
            [
                "author@example.com",
                "co-author@example.com",
                "committer@example.com",
                "new@example.com",
                "test@example.com",
            ]
            .map(String::from)
            .into()
        );
    }

    #[test]
    fn less_staying_open_drops_quitting_on_one_screen() {
        assert_eq!(less_staying_open(None), "FRX -+F");
        assert_eq!(less_staying_open(Some("FRSX")), "FRSX -+F");
        assert_eq!(less_staying_open(Some("-R -i")), "-R -i -+F");
    }

    /// A descriptor that is not close-on-exec, as a pipe another thread is creating on macOS
    /// is for a moment, is not inherited by a command git is run like: it holds only stdin,
    /// stdout and stderr.
    #[test]
    fn git_inherits_no_descriptor_the_parent_left_open_across_exec() {
        use std::os::fd::{FromRawFd, OwnedFd};
        let mut ends = [0; 2];
        // SAFETY: `ends` has room for the two descriptors `pipe` writes.
        assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
        // SAFETY: `pipe` just opened both, and nothing else owns them.
        let _pipe = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };

        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"for path in /dev/fd/*; do echo "${path##*/}"; done"#,
        ]);
        inherit_only_stdio(&mut command);
        let descriptors = String::from_utf8(command.output().unwrap().stdout).unwrap();
        // The listing holds the directory open as the lowest free descriptor, 3.
        assert_eq!(descriptors, "0\n1\n2\n3\n");
    }

    /// The work on `commit` before it is merged into `main`.
    fn unmerged(commit: CommitId) -> Work {
        Work::Unmerged {
            target: "main".into(),
            commit,
        }
    }

    #[test]
    fn opening_from_a_linked_worktree_finds_the_main_checkout() {
        let repo = TestRepo::new();
        let path = repo.worktree_path("wf/k3f9");
        repo.prepare_worktree("wf/k3f9", &path, "main");
        let opened = GitCli::open(&path).unwrap();
        assert_eq!(
            opened.repository().canonicalize().unwrap(),
            repo.directory().canonicalize().unwrap()
        );
    }

    #[test]
    fn work_starts_at_the_target_branch_not_at_a_tag_of_its_name() {
        let repo = TestRepo::new();
        let first = repo.main();
        repo.write(&repo.directory(), "file.txt", "changed\n");
        let second = repo.commit(&repo.directory(), "second");
        git_in(
            &repo.directory(),
            &["-c", "tag.gpgsign=false", "tag", "main", &first.to_string()],
        );
        let item = TaskId::from_bytes([7; 32]);
        assert_eq!(repo.git.starting_commit(item, "main").unwrap(), second);
    }

    #[test]
    fn a_separate_git_directory_is_found_from_a_worktree() {
        let root = tempfile::TempDir::new().unwrap();
        let repository = root.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git_in(
            &repository,
            &[
                "init",
                "--quiet",
                "--initial-branch=main",
                "--separate-git-dir",
                root.path().join("elsewhere").to_str().unwrap(),
            ],
        );
        git_in(&repository, &["config", "user.name", "Test"]);
        git_in(&repository, &["config", "user.email", "test@example.com"]);
        git_in(&repository, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repository.join("file.txt"), "one\n").unwrap();
        git_in(&repository, &["add", "--all"]);
        git_in(&repository, &["commit", "--quiet", "-m", "first"]);
        let git = GitCli::open(&repository).unwrap();
        let path = root.path().join("worktrees/wf/k3f9");
        git_in(
            &repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "wf/k3f9",
                path.to_str().unwrap(),
                "main",
            ],
        );
        // Git lists the git directory as the main worktree when it is not in `.git`.
        let opened = GitCli::open(&path).unwrap();
        assert_eq!(opened.repository(), git.repository());
        assert_eq!(opened.git_directory, git.git_directory);
        assert_eq!(
            opened.git_directory.canonicalize().unwrap(),
            root.path().join("elsewhere").canonicalize().unwrap()
        );
    }

    #[test]
    fn a_directory_that_is_not_a_repository_is_refused() {
        let directory = tempfile::TempDir::new().unwrap();
        assert!(GitCli::open(directory.path()).is_err());
    }

    #[test]
    fn opening_from_a_subdirectory_finds_the_repository() {
        let repo = TestRepo::new();
        let sub = repo.directory().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let opened = GitCli::open(&sub).unwrap();
        assert_eq!(
            opened.repository().canonicalize().unwrap(),
            repo.directory().canonicalize().unwrap()
        );
    }

    #[test]
    fn no_repository_is_made_for_an_agent_that_git_has_no_address_for() {
        let repo = TestRepo::new();
        let git = GitCli::open(&repo.directory()).unwrap();
        git_in(&repo.directory(), &["config", "--unset", "user.email"]);
        let path = repo.root.path().join("agent");
        let refused = git.create_agent_repository(&path, "wf/k3f9", repo.main());
        let key = match refused {
            Err(VcsError::NotConfigured { key, .. }) => key,
            other => panic!("{other:?}"),
        };
        assert_eq!(key, "user.email");
        assert!(!path.exists());
    }

    #[test]
    fn hooks_and_an_fsmonitor_in_the_config_never_run() {
        use std::os::unix::fs::PermissionsExt;

        let repo = TestRepo::new();
        let ran = repo.root.path().join("ran");
        let script = |name: &str| {
            let path = repo.root.path().join("hooks").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let marker = ran.join(name);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\nmkdir -p '{}' && touch '{}'\n",
                    ran.display(),
                    marker.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        script("post-checkout");
        let hooks = repo.root.path().join("hooks");
        let fsmonitor = script("fsmonitor");
        git_in(
            &repo.directory(),
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        git_in(
            &repo.directory(),
            &["config", "core.fsmonitor", fsmonitor.to_str().unwrap()],
        );

        let path = repo.root.path().join("agent");
        repo.git
            .create_agent_repository(&path, "wf/k3f9", repo.main())
            .unwrap();
        assert!(repo.git.is_clean(&path).unwrap());
        assert!(!ran.exists(), "git ran {:?}", std::fs::read_dir(&ran).ok());
    }

    #[test]
    fn hooks_in_the_config_that_fail_stop_neither_an_import_nor_a_merge() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let branch = item_branch(item);
        let before = repo.main();
        if !crate::testing::configure_failing_hooks(&repo.directory()) {
            return;
        }

        let path = repo.root.path().join("agent");
        repo.git
            .create_agent_repository(&path, &branch, before)
            .unwrap();
        crate::testing::set_identity(&path);
        let commit = commit_in(&path, "a.txt", "a\n");
        let imported = repo
            .git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();
        assert!(matches!(imported, Import::Imported { .. }));
        let merged = repo
            .git
            .merge("main", commit, "Merge a", &CommitSigning::AsConfigured)
            .unwrap();
        assert!(matches!(merged, MergeOutcome::Merged { .. }));
        assert_ne!(repo.main(), before);
    }

    #[test]
    fn pruning_forgets_the_worktrees_whose_directories_are_gone() {
        let repo = TestRepo::new();
        let (gone, kept) = (repo.worktree_path("gone"), repo.worktree_path("kept"));
        repo.prepare_worktree("wf/gone", &gone, "main");
        repo.prepare_worktree("wf/kept", &kept, "main");
        std::fs::remove_dir_all(&gone).unwrap();
        repo.git.prune_worktrees().unwrap();
        let listed: Vec<PathBuf> = repo
            .git
            .worktrees()
            .unwrap()
            .into_iter()
            .map(|worktree| worktree.path)
            .collect();
        assert_eq!(listed.len(), 2, "{listed:?}");
        assert!(listed.iter().any(|path| same_path(path, &kept)));
    }

    #[test]
    fn the_diff_is_what_the_branch_changed_since_the_target() {
        let repo = TestRepo::new();
        let commit = repo.work("wf/k3f9", "file.txt", "one\ntwo\nthree\nfour\n");
        let main = repo.directory();
        repo.write(&main, "other.txt", "elsewhere\n");
        repo.commit(&main, "unrelated");
        let work = unmerged(commit);
        let diff = repo.git.diff(&work, &[]).unwrap();
        assert!(diff.contains("+four"), "{diff}");
        assert!(!diff.contains("elsewhere"), "{diff}");
        let stat = repo.git.diff(&work, &["--stat".into()]).unwrap();
        assert!(stat.contains("file.txt | 1 +"), "{stat}");
    }

    #[test]
    fn the_diff_of_merged_work_is_what_the_merge_brought_in_after_the_target_moved_on() {
        let repo = TestRepo::new();
        let commit = repo.work("wf/k3f9", "file.txt", "one\ntwo\nthree\nfour\n");
        let main = repo.directory();
        repo.write(&main, "before.txt", "already there\n");
        repo.commit(&main, "before the merge");
        let MergeOutcome::Merged { commit: merge } = repo
            .git
            .merge("main", commit, "Merge #k3f9", &CommitSigning::AsConfigured)
            .unwrap()
        else {
            panic!("expected a merge");
        };
        repo.write(&main, "after.txt", "later\n");
        repo.commit(&main, "after the merge");
        assert_eq!(repo.git.diff(&unmerged(commit), &[]).unwrap(), "");

        let work = Work::Merged {
            merge,
            onto: None,
            commit,
        };
        let diff = repo.git.diff(&work, &[]).unwrap();
        assert!(diff.contains("+four"), "{diff}");
        assert!(!diff.contains("already there"), "{diff}");
        assert!(!diff.contains("later"), "{diff}");
        let files = repo.git.file_diffs(&work).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, "file.txt");
    }

    #[test]
    fn the_diff_as_data_ignores_how_the_config_says_a_diff_looks() {
        let repo = TestRepo::new();
        let main = repo.directory();
        for (key, value) in [
            ("color.diff", "always"),
            ("diff.noprefix", "true"),
            ("diff.mnemonicPrefix", "true"),
        ] {
            git_in(&main, &["config", key, value]);
        }
        let commit = repo.work("wf/k3f9", "file.txt", "one\n2\nthree\nfour\n");
        let files = repo.git.file_diffs(&unmerged(commit)).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, "file.txt");
        assert_eq!(files[0].counts(), (2, 1));
        let crate::diff::Content::Text(hunks) = &files[0].content else {
            panic!("a text diff: {files:?}");
        };
        let added: Vec<_> = hunks[0]
            .lines
            .iter()
            .filter(|line| line.marker() == '+')
            .map(|line| (line.new_number(), line.text()))
            .collect();
        assert_eq!(added, [(Some(2), "2"), (Some(4), "four")]);
    }

    #[test]
    fn the_main_checkout_goes_to_a_commit_and_back() {
        let repo = TestRepo::new();
        let commit = repo.work("wf/k3f9", "file.txt", "one\ntwo\nthree\nfour\n");
        let main = repo.directory();
        assert!(matches!(
            repo.git.checkout_previous(),
            Err(VcsError::NoPreviousCheckout(_))
        ));
        repo.git.checkout_detached(commit).unwrap();
        assert_eq!(
            git_in(&main, &["rev-parse", "HEAD"]).trim(),
            commit.to_string()
        );
        repo.git.checkout_previous().unwrap();
        assert_eq!(
            git_in(&main, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "main"
        );
        repo.write(&main, "file.txt", "changed\n");
        assert!(matches!(
            repo.git.checkout_detached(commit),
            Err(VcsError::DirtyCheckout(_))
        ));
    }

    #[test]
    fn a_branch_can_be_deleted_after_its_worktree_is_gone() {
        let repo = TestRepo::new();
        repo.work("wf/k3f9", "a.txt", "a\n");
        repo.remove_worktree(&repo.worktree_path("wf/k3f9"));
        repo.git.delete_branch("wf/k3f9").unwrap();
        assert!(matches!(
            repo.git.branch_head("wf/k3f9"),
            Err(VcsError::NoBranch(_))
        ));
    }

    #[test]
    fn a_clean_merge_moves_the_target_to_a_merge_of_both() {
        let repo = TestRepo::new();
        let work = repo.work("wf/k3f9", "a.txt", "a\n");
        let before = repo.main();
        let outcome = repo
            .git
            .merge(
                "main",
                work,
                "Merge #k3f9: add a",
                &CommitSigning::AsConfigured,
            )
            .unwrap();
        let MergeOutcome::Merged { commit } = outcome else {
            panic!("expected a merge, got {outcome:?}");
        };
        assert_eq!(repo.main(), commit);
        assert_eq!(repo.parents(commit), [before.to_string(), work.to_string()]);
        assert_eq!(
            git_in(&repo.directory(), &["log", "-1", "--format=%s", "main"]),
            "Merge #k3f9: add a"
        );
    }

    #[test]
    fn merges_are_signed_as_configured_or_not_at_all() {
        let repo = TestRepo::new();
        repo.sign_with_a_fake_signer();
        let main = repo.directory();
        let signed = |commit: CommitId| {
            git_in(&main, &["cat-file", "commit", &commit.to_string()]).contains("gpgsig")
        };
        for (branch, signing, expected) in [
            ("wf/a", CommitSigning::Unsigned, false),
            ("wf/b", CommitSigning::AsConfigured, true),
        ] {
            let work = repo.work(branch, &format!("{}.txt", &branch[3..]), "x\n");
            let MergeOutcome::Merged { commit } =
                repo.git.merge("main", work, "Merge", &signing).unwrap()
            else {
                panic!("expected a merge");
            };
            assert_eq!(signed(commit), expected, "{signing:?}");
        }

        // With the device's key, the merge verifies against the devices of the workforce.
        let device = wf_core::identity::DeviceSigner::generate([7; 32]);
        let key = repo.root.path().join("device-key");
        std::fs::write(&key, crate::signing::device_private_key(&device).unwrap()).unwrap();
        std::fs::set_permissions(&key, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let allowed = repo.root.path().join("allowed_signers");
        std::fs::write(
            &allowed,
            crate::signing::allowed_signer("ada@laptop", device.key()).unwrap(),
        )
        .unwrap();
        let work = repo.work("wf/c", "c.txt", "c\n");
        let MergeOutcome::Merged { commit } = repo
            .git
            .merge("main", work, "Merge", &CommitSigning::Key(key))
            .unwrap()
        else {
            panic!("expected a merge");
        };
        let verified = Command::new("git")
            .args([
                "-c",
                &format!("gpg.ssh.allowedSignersFile={}", allowed.display()),
            ])
            .args(["-c", "gpg.ssh.program=ssh-keygen"])
            .args(["verify-commit", &commit.to_string()])
            .current_dir(&main)
            .output()
            .unwrap();
        assert!(
            verified.status.success(),
            "{}",
            String::from_utf8_lossy(&verified.stderr)
        );
        assert!(String::from_utf8_lossy(&verified.stderr).contains("ada@laptop"));
    }

    #[test]
    fn a_merge_tree_is_committed_only_while_the_target_is_where_it_was_made() {
        let repo = TestRepo::new();
        let work = repo.work("wf/k3f9", "a.txt", "a\n");
        let MergeTree::Clean { base, tree, .. } =
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap()
        else {
            panic!("expected a clean merge");
        };
        assert_eq!(base, repo.git.branch_head("main").unwrap());
        let main = repo.directory();
        assert_eq!(
            git_in(&main, &["ls-tree", "--name-only", &tree.to_string()]),
            "a.txt\nfile.txt"
        );
        assert_eq!(repo.git.tree_of(base).unwrap().to_string().len(), 40);

        repo.write(&main, "b.txt", "b\n");
        repo.commit(&main, "main moves on");
        let moved = repo
            .git
            .land(
                "main",
                base,
                tree,
                work,
                work,
                &Landing::Merge {
                    message: "Merge".into(),
                },
                &CommitSigning::Unsigned,
            )
            .unwrap();
        assert_eq!(moved, MergeOutcome::TargetMoved);

        let MergeTree::Clean { base, tree, .. } =
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap()
        else {
            panic!("expected a clean merge");
        };
        let MergeOutcome::Merged { commit } = repo
            .git
            .land(
                "main",
                base,
                tree,
                work,
                work,
                &Landing::Merge {
                    message: "Merge".into(),
                },
                &CommitSigning::Unsigned,
            )
            .unwrap()
        else {
            panic!("expected a merge");
        };
        assert_eq!(repo.git.branch_head("main").unwrap(), commit);
        assert_eq!(repo.git.tree_of(commit).unwrap(), tree);
        assert_eq!(
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap(),
            MergeTree::Landed { commit }
        );
    }

    #[test]
    fn merging_what_is_merged_already_names_the_earlier_merge() {
        let repo = TestRepo::new();
        let work = repo.work("wf/k3f9", "a.txt", "a\n");
        let MergeOutcome::Merged { commit: first } = repo
            .git
            .merge("main", work, "Merge #k3f9", &CommitSigning::AsConfigured)
            .unwrap()
        else {
            panic!("expected a merge");
        };
        let main = repo.directory();
        repo.write(&main, "b.txt", "b\n");
        let later = repo.commit(&main, "later work on main");
        let again = repo
            .git
            .merge("main", work, "Merge #k3f9", &CommitSigning::AsConfigured)
            .unwrap();
        assert_eq!(again, MergeOutcome::Merged { commit: first });
        assert_eq!(repo.main(), later, "nothing new on main");
    }

    #[test]
    fn a_target_that_is_not_checked_out_moves_by_its_reference() {
        let repo = TestRepo::new();
        let work = repo.work("wf/k3f9", "a.txt", "a\n");
        git_in(&repo.directory(), &["checkout", "--quiet", "--detach"]);
        let outcome = repo
            .git
            .merge(
                "main",
                work,
                "Merge #k3f9: add a",
                &CommitSigning::AsConfigured,
            )
            .unwrap();
        let MergeOutcome::Merged { commit } = outcome else {
            panic!("expected a merge, got {outcome:?}");
        };
        assert_eq!(repo.main(), commit);
    }

    #[test]
    fn work_that_conflicts_is_reported_and_nothing_moves() {
        let repo = TestRepo::new();
        let work = repo.work("wf/k3f9", "file.txt", "one\nTWO\nthree\n");
        let main = repo.directory();
        repo.write(&main, "file.txt", "one\n2\nthree\n");
        let before = repo.commit(&main, "conflicting change");
        let outcome = repo
            .git
            .merge("main", work, "Merge #k3f9", &CommitSigning::AsConfigured)
            .unwrap();
        assert_eq!(
            outcome,
            MergeOutcome::Conflict {
                paths: vec!["file.txt".into()]
            }
        );
        assert_eq!(repo.main(), before);
    }

    #[test]
    fn work_fast_forwarded_into_the_target_is_itself_what_landed() {
        let repo = TestRepo::new();
        let work = repo.work("wf/k3f9", "a.txt", "a\n");
        let main = repo.directory();
        git_in(&main, &["merge", "--quiet", "--ff-only", "wf/k3f9"]);
        repo.write(&main, "b.txt", "b\n");
        let later = repo.commit(&main, "later work on main");
        assert_eq!(
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap(),
            MergeTree::Landed { commit: work }
        );
        assert_eq!(repo.main(), later);
    }

    #[test]
    fn a_dependent_branch_merged_later_does_not_replace_the_merge_that_landed() {
        let repo = TestRepo::new();
        let work = repo.work("wf/k3f9", "a.txt", "a\n");
        let MergeOutcome::Merged { commit: first } = repo
            .git
            .merge("main", work, "Merge #k3f9", &CommitSigning::AsConfigured)
            .unwrap()
        else {
            panic!("expected a merge");
        };
        let dependent_path = repo.worktree_path("wf/dependent");
        git_in(
            &repo.directory(),
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "wf/dependent",
                dependent_path.to_str().unwrap(),
                &work.to_string(),
            ],
        );
        repo.write(&dependent_path, "d.txt", "d\n");
        let dependent = repo.commit(&dependent_path, "dependent work");
        let MergeOutcome::Merged { commit: second } = repo
            .git
            .merge(
                "main",
                dependent,
                "Merge #dependent",
                &CommitSigning::AsConfigured,
            )
            .unwrap()
        else {
            panic!("expected a merge");
        };
        assert_ne!(first, second);
        assert_eq!(
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap(),
            MergeTree::Landed { commit: first }
        );
    }

    #[test]
    fn conflicting_paths_are_reported_as_they_are_named() {
        let repo = TestRepo::new();
        let name = "\u{e4} b.txt";
        let base = repo.directory();
        repo.write(&base, name, "one\n");
        repo.commit(&base, "add the file");
        let work = repo.work("wf/k3f9", name, "work\n");
        let main = repo.directory();
        repo.write(&main, name, "main\n");
        repo.commit(&main, "conflicting change");
        assert_eq!(
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap(),
            MergeTree::Conflict {
                paths: vec![name.into()]
            }
        );
    }

    /// The repository of the agent `@ada/coder` on `wf/k3f9`, started at `main`, and git there.
    fn agent_repository(repo: &TestRepo) -> (PathBuf, GitCli) {
        let path = repo.root.path().join("agent");
        let made = repo
            .git
            .create_agent_repository(&path, "wf/k3f9", repo.main())
            .unwrap();
        assert!(made);
        for (key, value) in [
            ("user.name", "@ada/coder"),
            ("user.email", "ada@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git_in(&path, &["config", key, value]);
        }
        (path.clone(), GitCli::open(&path).unwrap())
    }

    /// Commits `name` with `text` in the agent's repository at `path`.
    fn commit_in(path: &Path, name: &str, text: &str) -> CommitId {
        std::fs::write(path.join(name), text).unwrap();
        git_in(path, &["add", "--all"]);
        git_in(
            path,
            &["commit", "--quiet", "-m", &format!("change {name}")],
        );
        let oid: GitOid = git_in(path, &["rev-parse", "HEAD"]).parse().unwrap();
        CommitId::Git(oid)
    }

    /// Commits to `main` in the principal's checkout.
    fn commit_to_main(repo: &TestRepo, name: &str, text: &str) -> CommitId {
        let main = repo.directory();
        repo.write(&main, name, text);
        repo.commit(&main, &format!("main: {name}"))
    }

    /// How many commits the agent's branch has on top of `onto`.
    fn ahead(path: &Path, onto: CommitId) -> usize {
        git_in(path, &["rev-list", "--count", &format!("{onto}..HEAD")])
            .parse()
            .unwrap()
    }

    #[test]
    fn an_agent_repository_starts_at_the_commit_with_the_principals_objects_as_alternates() {
        let repo = TestRepo::new();
        let (path, agent) = agent_repository(&repo);
        assert!(path.join("file.txt").is_file());
        assert_eq!(agent.branch_head("wf/k3f9").unwrap(), repo.main());
        assert_eq!(
            git_in(&path, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "wf/k3f9"
        );
        assert_eq!(git_in(&path, &["remote"]), "");
        let alternates =
            std::fs::read_to_string(path.join(".git/objects/info/alternates")).unwrap();
        assert_eq!(
            Path::new(alternates.trim()).canonicalize().unwrap(),
            repo.directory()
                .join(".git/objects")
                .canonicalize()
                .unwrap()
        );
        assert_eq!(
            git_in(&path, &["count-objects", "-v"]).lines().next(),
            Some("count: 0")
        );
    }

    #[test]
    fn creating_the_agent_repository_again_keeps_what_is_there() {
        let repo = TestRepo::new();
        let (path, _) = agent_repository(&repo);
        let work = commit_in(&path, "a.txt", "a\n");
        let made = repo
            .git
            .create_agent_repository(&path, "wf/k3f9", repo.main())
            .unwrap();
        assert!(!made);
        assert_eq!(git_in(&path, &["rev-parse", "HEAD"]), work.to_string());
    }

    #[test]
    fn work_continues_at_the_branch_of_the_item_when_the_principal_has_it() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        assert_eq!(repo.git.starting_commit(item, "main").unwrap(), repo.main());
        let work = repo.work(&item_branch(item), "a.txt", "a\n");
        assert_eq!(repo.git.starting_commit(item, "main").unwrap(), work);
        assert!(matches!(
            repo.git.starting_commit(item, "trunk"),
            Ok(found) if found == work
        ));
        let other = TaskId::from_bytes([8; 32]);
        assert!(matches!(
            repo.git.starting_commit(other, "trunk"),
            Err(VcsError::NoBranch(name)) if name == "trunk"
        ));
    }

    #[test]
    fn a_reviewer_gets_a_repository_with_the_commit_checked_out_detached() {
        let repo = TestRepo::new();
        let commit = repo.work("wf/k3f9", "a.txt", "a\n");
        let path = repo.root.path().join("review");
        repo.git.create_review_repository(&path, commit).unwrap();
        assert!(path.join("a.txt").is_file());
        assert_eq!(git_in(&path, &["rev-parse", "HEAD"]), commit.to_string());
        assert_eq!(
            git_in(&path, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "HEAD"
        );
        assert_eq!(git_in(&path, &["status", "--porcelain"]), "");
    }

    #[test]
    fn the_head_of_the_agents_branch_is_read_from_a_loose_or_a_packed_reference() {
        let repo = TestRepo::new();
        let (path, _) = agent_repository(&repo);
        let work = commit_in(&path, "a.txt", "a\n");
        assert_eq!(agent_branch_head(&path, "wf/k3f9"), Some(work));
        git_in(&path, &["pack-refs", "--all"]);
        assert!(!path.join(".git/refs/heads/wf/k3f9").exists());
        assert_eq!(agent_branch_head(&path, "wf/k3f9"), Some(work));
        assert_eq!(agent_branch_head(&path, "wf/other"), None);
    }

    #[test]
    fn a_reference_that_is_not_a_commit_id_or_is_a_link_names_no_head() {
        let repo = TestRepo::new();
        let (path, _) = agent_repository(&repo);
        let reference = path.join(".git/refs/heads/wf/k3f9");
        std::fs::write(&reference, "ref: refs/heads/main\n").unwrap();
        assert_eq!(agent_branch_head(&path, "wf/k3f9"), None);
        std::fs::remove_file(&reference).unwrap();
        let elsewhere = repo.root.path().join("elsewhere");
        std::fs::write(&elsewhere, format!("{}\n", repo.main())).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &reference).unwrap();
        assert_eq!(agent_branch_head(&path, "wf/k3f9"), None);
    }

    #[test]
    fn imported_commits_are_in_the_principals_repository_without_the_agents() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let path = repo.root.path().join("agent");
        let branch = item_branch(item);
        repo.git
            .create_agent_repository(&path, &branch, repo.main())
            .unwrap();
        git_in(&path, &["config", "user.name", "Ada"]);
        git_in(&path, &["config", "user.email", "ada@example.com"]);
        git_in(&path, &["config", "commit.gpgsign", "false"]);
        commit_in(&path, "a.txt", "a\n");
        let head = commit_in(&path, "b.txt", "b\n");
        assert!(repo.git.branch_head(&branch).is_err());

        let imported = repo
            .git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();
        assert_eq!(imported, Import::Imported { commit: head });
        assert_eq!(repo.git.branch_head(&branch).unwrap(), head);
        assert_eq!(repo.git.commits_ahead("main", head).unwrap(), 2);

        // Without the agent's repository the commits and their files are all there.
        std::fs::remove_dir_all(&path).unwrap();
        git_in(&repo.directory(), &["fsck", "--strict", "--no-dangling"]);
        assert_eq!(
            git_in(&repo.directory(), &["show", &format!("{head}:b.txt")]),
            "b"
        );
        assert_eq!(
            git_in(&repo.directory(), &["show", &format!("{head}~1:a.txt")]),
            "a"
        );
    }

    #[test]
    fn a_submission_must_contain_the_target_and_is_otherwise_left_out() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let path = repo.root.path().join("agent");
        let branch = item_branch(item);
        repo.git
            .create_agent_repository(&path, &branch, repo.main())
            .unwrap();
        git_in(&path, &["config", "user.name", "Ada"]);
        git_in(&path, &["config", "user.email", "ada@example.com"]);
        git_in(&path, &["config", "commit.gpgsign", "false"]);
        let head = commit_in(&path, "a.txt", "a\n");
        commit_to_main(&repo, "b.txt", "b\n");

        let behind = repo
            .git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();
        assert_eq!(behind, Import::BehindTarget);
        assert!(repo.git.branch_head(&branch).is_err());

        // Work in progress is copied all the same, for the principal to look at.
        let progress = repo
            .git
            .import_commits(&path, item, "main", ImportMode::InProgress)
            .unwrap();
        assert_eq!(progress, Import::Imported { commit: head });
    }

    #[test]
    fn a_repository_without_commits_of_the_item_imports_nothing() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let path = repo.root.path().join("agent");
        repo.git
            .create_agent_repository(&path, "wf/other", repo.main())
            .unwrap();
        assert_eq!(
            repo.git
                .import_commits(&path, item, "main", ImportMode::Submission)
                .unwrap(),
            Import::NoCommits
        );
    }

    #[test]
    fn importing_runs_no_hook_filter_or_program_of_the_agents_config() {
        use std::os::unix::fs::PermissionsExt;

        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let path = repo.root.path().join("agent");
        let branch = item_branch(item);
        repo.git
            .create_agent_repository(&path, &branch, repo.main())
            .unwrap();
        git_in(&path, &["config", "user.name", "Ada"]);
        git_in(&path, &["config", "user.email", "ada@example.com"]);
        git_in(&path, &["config", "commit.gpgsign", "false"]);
        commit_in(&path, "a.txt", "a\n");
        let ran = repo.root.path().join("ran");
        let script = repo.root.path().join("script");
        std::fs::write(&script, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = script.to_str().unwrap();
        for key in [
            "core.fsmonitor",
            "core.hooksPath",
            "core.pager",
            "core.sshCommand",
            "uploadpack.packObjectsHook",
            "gc.auto",
        ] {
            git_in(&path, &["config", key, script]);
        }
        git_in(&path, &["config", "alias.rev-list", &format!("!{script}")]);
        let imported = repo
            .git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();
        assert!(matches!(imported, Import::Imported { .. }));
        assert!(!ran.exists());
    }

    #[test]
    fn an_edited_alternates_file_adds_no_object_that_the_commit_does_not_reach() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let path = repo.root.path().join("agent");
        let branch = item_branch(item);
        repo.git
            .create_agent_repository(&path, &branch, repo.main())
            .unwrap();
        git_in(&path, &["config", "user.name", "Ada"]);
        git_in(&path, &["config", "user.email", "ada@example.com"]);
        git_in(&path, &["config", "commit.gpgsign", "false"]);
        // An object in some repository the alternates file points at, which no commit reaches.
        let stranger = repo.root.path().join("stranger");
        std::fs::create_dir(&stranger).unwrap();
        crate::testing::init_repository(&stranger);
        let unreachable = git_in(&stranger, &["hash-object", "-w", "--stdin"]);
        let _ = unreachable;
        let alternates = path.join(".git/objects/info/alternates");
        let mut text = std::fs::read_to_string(&alternates).unwrap();
        text.push_str(&format!("{}\n", stranger.join(".git/objects").display()));
        std::fs::write(&alternates, text).unwrap();
        let head = commit_in(&path, "a.txt", "a\n");

        repo.git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();
        assert_eq!(repo.git.branch_head(&branch).unwrap(), head);
        let packed = git_in(&repo.directory(), &["count-objects", "-v"]);
        assert!(
            packed.contains("in-pack: 3") || packed.contains("in-pack: 0"),
            "{packed}"
        );
    }

    /// An agent repository for the item `[7; 32]` with git configured, and that item.
    fn agent_repository_of_item(repo: &TestRepo) -> (PathBuf, TaskId, String) {
        let item = TaskId::from_bytes([7; 32]);
        let path = repo.root.path().join("agent");
        let branch = item_branch(item);
        repo.git
            .create_agent_repository(&path, &branch, repo.main())
            .unwrap();
        git_in(&path, &["config", "user.name", "Ada"]);
        git_in(&path, &["config", "user.email", "ada@example.com"]);
        git_in(&path, &["config", "commit.gpgsign", "false"]);
        (path, item, branch)
    }

    #[test]
    fn a_commit_graph_in_the_agents_objects_is_not_believed() {
        let repo = TestRepo::new();
        let (path, item, branch) = agent_repository_of_item(&repo);
        let head = commit_in(&path, "a.txt", "a\n");
        commit_to_main(&repo, "b.txt", "b\n");
        git_in(&path, &["commit-graph", "write", "--reachable"]);
        let graph = path.join(".git/objects/info/commit-graph");
        assert!(graph.exists());
        // A graph that is not one is ignored, and a valid one does not make the head contain
        // what it lacks.
        let behind = repo
            .git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();
        assert_eq!(behind, Import::BehindTarget);
        let mut bytes = std::fs::read(&graph).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        std::fs::remove_file(&graph).unwrap();
        std::fs::write(&graph, bytes).unwrap();
        let progress = repo
            .git
            .import_commits(&path, item, "main", ImportMode::InProgress)
            .unwrap();
        assert_eq!(progress, Import::Imported { commit: head });
        assert_eq!(repo.git.branch_head(&branch).unwrap(), head);
    }

    #[test]
    fn a_tree_with_a_dot_git_entry_is_not_imported() {
        let repo = TestRepo::new();
        let (path, item, branch) = agent_repository_of_item(&repo);
        let script = r#"
            blob=$(echo x | git hash-object -w --stdin)
            tree=$({ printf '100644 .git\0'; perl -e 'print pack "H*", shift' "$blob"; } | git hash-object -t tree -w --stdin --literally)
            commit=$(git commit-tree "$tree" -p HEAD -m bad)
            git update-ref "refs/heads/$1" "$commit"
        "#;
        let status = Command::new("sh")
            .args(["-c", script, "sh", &branch])
            .current_dir(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let imported = repo
            .git
            .import_commits(&path, item, "main", ImportMode::InProgress);
        assert!(imported.is_err(), "{imported:?}");
        assert!(repo.git.branch_head(&branch).is_err());
    }

    #[test]
    fn a_packed_refs_that_is_not_a_regular_file_is_not_read() {
        let repo = TestRepo::new();
        let (path, _, branch) = agent_repository_of_item(&repo);
        let packed = path.join(".git/packed-refs");
        std::fs::remove_file(path.join(".git/refs/heads").join(&branch)).ok();
        std::os::unix::fs::symlink("/dev/zero", &packed).unwrap();
        assert_eq!(agent_branch_head(&path, &branch), None);
        std::fs::remove_file(&packed).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&packed)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(agent_branch_head(&path, &branch), None);
        std::fs::remove_file(&packed).unwrap();
        std::fs::write(&packed, vec![b'#'; 17 * 1024 * 1024]).unwrap();
        assert_eq!(agent_branch_head(&path, &branch), None);
    }

    #[test]
    fn an_agent_cannot_move_the_target_or_another_items_branch_through_an_import() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let other = TaskId::from_bytes([8; 32]);
        let other_work = repo.work(&item_branch(other), "other.txt", "other\n");
        let path = repo.root.path().join("agent");
        let branch = item_branch(item);
        repo.git
            .create_agent_repository(&path, &branch, repo.main())
            .unwrap();
        git_in(&path, &["config", "user.name", "Ada"]);
        git_in(&path, &["config", "user.email", "ada@example.com"]);
        git_in(&path, &["config", "commit.gpgsign", "false"]);
        let head = commit_in(&path, "a.txt", "a\n");
        // The agent points `main` and the other item's branch of its own repository anywhere.
        git_in(&path, &["branch", "main", "HEAD"]);
        git_in(&path, &["branch", &item_branch(other), "HEAD"]);
        git_in(&path, &["-c", "tag.gpgsign=false", "tag", "main", "HEAD"]);
        let main = repo.main();

        let imported = repo
            .git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();
        assert_eq!(imported, Import::Imported { commit: head });
        assert_eq!(repo.main(), main, "the target is where it was");
        assert_eq!(
            repo.git.branch_head(&item_branch(other)).unwrap(),
            other_work,
            "another item's branch is where it was"
        );
        assert_eq!(
            git_in(&repo.directory(), &["tag", "--list"]),
            "",
            "no tag came along"
        );
    }

    #[test]
    fn removing_the_agent_repository_keeps_the_imported_commits_and_ignores_a_missing_one() {
        let repo = TestRepo::new();
        let (path, _) = agent_repository(&repo);
        remove_agent_repository(&path).unwrap();
        assert!(!path.exists());
        remove_agent_repository(&path).unwrap();
    }

    #[test]
    fn imported_commits_survive_removing_the_agent_repository_and_a_gc_in_either_one() {
        let repo = TestRepo::new();
        let item = TaskId::from_bytes([7; 32]);
        let path = repo.root.path().join("agent");
        repo.git
            .create_agent_repository(&path, &item_branch(item), repo.main())
            .unwrap();
        git_in(&path, &["config", "user.name", "Ada"]);
        git_in(&path, &["config", "user.email", "ada@example.com"]);
        git_in(&path, &["config", "commit.gpgsign", "false"]);
        let first = commit_in(&path, "a.txt", "a\n");
        let head = commit_in(&path, "b.txt", "b\n");
        let main = repo.main();
        repo.git
            .import_commits(&path, item, "main", ImportMode::Submission)
            .unwrap();

        // Packed references and a gc in either repository change no reference of the other.
        git_in(&path, &["pack-refs", "--all"]);
        git_in(&path, &["gc", "--quiet", "--prune=now"]);
        git_in(&repo.directory(), &["gc", "--quiet", "--prune=now"]);
        assert_eq!(repo.main(), main);
        assert_eq!(repo.git.branch_head(&item_branch(item)).unwrap(), head);

        remove_agent_repository(&path).unwrap();
        let principal = repo.directory();
        git_in(&principal, &["fsck", "--strict"]);
        git_in(
            &principal,
            &["cat-file", "-e", &format!("{first}^{{commit}}")],
        );
        assert_eq!(git_in(&principal, &["show", &format!("{head}:b.txt")]), "b");
    }

    #[test]
    fn the_branch_is_rebased_onto_the_target_once() {
        let repo = TestRepo::new();
        let (directory, agent) = agent_repository(&repo);
        commit_in(&directory, "a.txt", "a\n");
        commit_in(&directory, "c.txt", "c\n");
        let target = commit_to_main(&repo, "b.txt", "b\n");

        assert_eq!(agent.rebase_plain(target).unwrap(), Rebase::Rebased);
        assert_eq!(ahead(&directory, target), 2);
        assert_eq!(
            git_in(&directory, &["rev-parse", "HEAD~2"]),
            target.to_string()
        );
        assert_eq!(
            git_in(&directory, &["log", "-2", "--format=%s"]),
            "change c.txt\nchange a.txt"
        );
        assert!(directory.join("b.txt").is_file());

        let head = agent.branch_head("wf/k3f9").unwrap();
        assert_eq!(agent.rebase_plain(target).unwrap(), Rebase::UpToDate);
        assert_eq!(agent.branch_head("wf/k3f9").unwrap(), head);
    }

    #[test]
    fn a_rebase_stops_at_each_conflict_until_the_files_are_resolved() {
        let repo = TestRepo::new();
        let (directory, agent) = agent_repository(&repo);
        commit_in(&directory, "file.txt", "one\nTWO\nthree\n");
        let work = commit_in(&directory, "file.txt", "one\nTWO\nTHREE\n");
        let target = commit_to_main(&repo, "file.txt", "one\n2\n3\n");
        let conflict = Rebase::Conflict {
            paths: vec!["file.txt".into()],
        };

        assert_eq!(agent.rebase_plain(target).unwrap(), conflict);
        assert_eq!(
            agent.stopped_rebase(&directory).unwrap(),
            StoppedRebase::Conflict {
                paths: vec!["file.txt".to_string()]
            }
        );
        // Nothing resolved yet: the same files are named again.
        assert_eq!(agent.rebase_plain(target).unwrap(), conflict);
        // Given up, the branch is checked out as it was; the next rebase stops at the same place.
        git_in(&directory, &["rebase", "--abort"]);
        assert_eq!(
            agent.stopped_rebase(&directory).unwrap(),
            StoppedRebase::NotStopped
        );
        assert_eq!(git_in(&directory, &["rev-parse", "HEAD"]), work.to_string());
        assert_eq!(agent.rebase_plain(target).unwrap(), conflict);

        // The first commit is resolved; the second conflicts in turn.
        repo.write(&directory, "file.txt", "one\nTWO\n3\n");
        assert_eq!(agent.rebase_plain(target).unwrap(), conflict);
        repo.write(&directory, "file.txt", "one\nTWO\nTHREE\n");
        assert_eq!(agent.rebase_plain(target).unwrap(), Rebase::Rebased);
        assert_eq!(
            agent.stopped_rebase(&directory).unwrap(),
            StoppedRebase::NotStopped
        );
        assert_eq!(ahead(&directory, target), 2);
        assert_eq!(
            std::fs::read_to_string(directory.join("file.txt")).unwrap(),
            "one\nTWO\nTHREE\n"
        );
    }

    #[test]
    fn a_binary_conflict_stays_a_conflict_until_it_is_staged() {
        let repo = TestRepo::new();
        std::fs::write(repo.directory().join("img.bin"), b"\0base").unwrap();
        repo.commit(&repo.directory(), "add the file");
        let (directory, agent) = agent_repository(&repo);
        std::fs::write(directory.join("img.bin"), b"\0work").unwrap();
        git_in(&directory, &["add", "img.bin"]);
        git_in(&directory, &["commit", "--quiet", "-m", "work"]);
        std::fs::write(repo.directory().join("img.bin"), b"\0main").unwrap();
        let target = repo.commit(&repo.directory(), "main side");
        let conflict = Rebase::Conflict {
            paths: vec!["img.bin".into()],
        };
        assert_eq!(agent.rebase_plain(target).unwrap(), conflict);
        // The directory holds the target's version without markers; that is not a resolution.
        assert_eq!(agent.rebase_plain(target).unwrap(), conflict);
        std::fs::write(directory.join("img.bin"), b"\0work").unwrap();
        git_in(&directory, &["add", "img.bin"]);
        assert_eq!(agent.rebase_plain(target).unwrap(), Rebase::Rebased);
        assert_eq!(std::fs::read(directory.join("img.bin")).unwrap(), b"\0work");
    }

    #[test]
    fn a_modify_delete_conflict_stays_a_conflict_until_it_is_staged() {
        for deleted_by_main in [true, false] {
            let repo = TestRepo::new();
            let base = repo.directory();
            std::fs::write(base.join("gone.txt"), "base\n").unwrap();
            repo.commit(&base, "add the file");
            let (directory, agent) = agent_repository(&repo);
            let target = if deleted_by_main {
                std::fs::write(directory.join("gone.txt"), "work\n").unwrap();
                git_in(&directory, &["add", "gone.txt"]);
                git_in(&directory, &["commit", "--quiet", "-m", "work"]);
                git_in(&base, &["rm", "--quiet", "gone.txt"]);
                git_in(&base, &["commit", "--quiet", "-m", "main side"]);
                repo.main()
            } else {
                // The branch deletes the file the target modified.
                git_in(&directory, &["rm", "--quiet", "gone.txt"]);
                git_in(&directory, &["commit", "--quiet", "-m", "work"]);
                std::fs::write(base.join("gone.txt"), "main\n").unwrap();
                repo.commit(&base, "main side")
            };
            let conflict = Rebase::Conflict {
                paths: vec!["gone.txt".into()],
            };
            assert_eq!(agent.rebase_plain(target).unwrap(), conflict);
            assert_eq!(agent.rebase_plain(target).unwrap(), conflict);
            git_in(&directory, &["rm", "--quiet", "--force", "gone.txt"]);
            assert_eq!(agent.rebase_plain(target).unwrap(), Rebase::Rebased);
        }
    }

    #[test]
    fn a_rebase_stopped_with_the_apply_backend_is_found() {
        let repo = TestRepo::new();
        let (directory, agent) = agent_repository(&repo);
        commit_in(&directory, "file.txt", "one\nTWO\n");
        commit_to_main(&repo, "file.txt", "one\n2\n");
        let output = Command::new("git")
            .current_dir(&directory)
            .args([
                "-c",
                "rebase.backend=apply",
                "rebase",
                &repo.main().to_string(),
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let rebase_apply = git_in(
            &directory,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "rebase-apply",
            ],
        );
        assert!(Path::new(rebase_apply.trim()).is_dir());
        assert_eq!(
            agent.stopped_rebase(&directory).unwrap(),
            StoppedRebase::Conflict {
                paths: vec!["file.txt".into()],
            }
        );
    }

    /// A commit with the tree of `main` and no history, on no branch.
    fn rootless_rewrite(repo: &TestRepo) -> CommitId {
        let commit = git_in(
            &repo.directory(),
            &["commit-tree", "main^{tree}", "-m", "rewritten"],
        );
        CommitId::Git(commit.parse().unwrap())
    }

    /// `main` from `old`, its tip, rewritten below it: the same tree on the parent of `old`, as a
    /// `git filter-branch` of the last commit leaves it. The commits the target was at are its
    /// chain.
    fn rewrite_below_the_tip(repo: &TestRepo, old: CommitId) -> (CommitId, BTreeSet<CommitId>) {
        let below = repo.commit_id(&format!("{old}^"), &repo.directory());
        let commit = git_in(
            &repo.directory(),
            &[
                "commit-tree",
                &format!("{old}^{{tree}}"),
                "-p",
                &below.to_string(),
                "-m",
                "rewritten",
            ],
        );
        let rewritten = CommitId::Git(commit.parse().unwrap());
        git_in(
            &repo.directory(),
            &["update-ref", "refs/heads/main", &rewritten.to_string()],
        );
        (rewritten, BTreeSet::from([below, old]))
    }

    #[test]
    fn work_on_a_rewritten_history_is_said_to_be_rewritten_and_work_begun_after_it_merges() {
        let repo = TestRepo::new();
        let old = commit_to_main(&repo, "b.txt", "b\n");
        let work = repo.work("wf/k3f9", "work.txt", "work\n");
        let (rewritten, mut chain) = rewrite_below_the_tip(&repo, old);
        assert_eq!(
            repo.git.merge_tree("main", work, &chain).unwrap(),
            MergeTree::Rewritten,
            "rewritten below the tip"
        );
        // Without the log, git alone would merge the old history back.
        assert!(matches!(
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap(),
            MergeTree::Clean { .. }
        ));

        chain.insert(rewritten);
        let after = repo.work("wf/m7p2", "after.txt", "after\n");
        assert!(
            matches!(
                repo.git.merge_tree("main", after, &chain).unwrap(),
                MergeTree::Clean { .. }
            ),
            "work begun after the rewrite merges"
        );

        let rootless = rootless_rewrite(&repo);
        git_in(
            &repo.directory(),
            &["update-ref", "refs/heads/main", &rootless.to_string()],
        );
        assert_eq!(
            repo.git.merge_tree("main", work, &BTreeSet::new()).unwrap(),
            MergeTree::Rewritten,
            "no history in common with the target"
        );
    }

    #[test]
    fn a_branch_is_not_rebased_onto_a_rewritten_history_or_a_target_whose_objects_are_gone() {
        let repo = TestRepo::new();
        let old = commit_to_main(&repo, "b.txt", "b\n");
        let (directory, agent) = agent_repository(&repo);
        let work = commit_in(&directory, "a.txt", "a\n");

        let missing = CommitId::Git("0123456789abcdef0123456789abcdef01234567".parse().unwrap());
        assert!(
            matches!(agent.rebase_plain(missing), Err(VcsError::Git { .. })),
            "objects that are gone are an error, not unrelated"
        );
        assert_eq!(agent.branch_head("wf/k3f9").unwrap(), work);

        let rootless = rootless_rewrite(&repo);
        assert_eq!(
            agent.rebase_plain(rootless).unwrap(),
            Rebase::Rewritten,
            "no history in common with the target"
        );
        assert_eq!(agent.branch_head("wf/k3f9").unwrap(), work);

        let (rewritten, chain) = rewrite_below_the_tip(&repo, old);
        assert_eq!(
            agent.rebase_with(rewritten, &chain, Vec::new()).unwrap(),
            Rebase::Rewritten,
            "rewritten below the tip"
        );
        assert_eq!(agent.branch_head("wf/k3f9").unwrap(), work);
    }

    #[test]
    fn a_branch_with_uncommitted_changes_is_not_rebased() {
        let repo = TestRepo::new();
        let (directory, agent) = agent_repository(&repo);
        let work = commit_in(&directory, "a.txt", "a\n");
        let target = commit_to_main(&repo, "b.txt", "b\n");
        repo.write(&directory, "file.txt", "uncommitted\n");
        assert_eq!(
            agent.rebase_plain(target).unwrap(),
            Rebase::DirtyCheckout(DirtyCheckout {
                directory: agent.repository().to_path_buf(),
                paths: vec!["file.txt".into()],
            })
        );
        assert_eq!(agent.branch_head("wf/k3f9").unwrap(), work);
        assert_eq!(
            std::fs::read_to_string(directory.join("file.txt")).unwrap(),
            "uncommitted\n"
        );
    }

    #[test]
    fn rebased_commits_are_signed_as_the_config_of_the_repository_says() {
        let repo = TestRepo::new();
        repo.sign_with_a_fake_signer();
        let (directory, agent) = agent_repository(&repo);
        commit_in(&directory, "a.txt", "a\n");
        let signed = || git_in(&directory, &["cat-file", "commit", "HEAD"]).contains("gpgsig");
        for (signing, expected) in [("false", false), ("true", true)] {
            let target = commit_to_main(&repo, "b.txt", &format!("{signing}\n"));
            for (key, value) in [
                ("commit.gpgsign", signing),
                ("gpg.format", "ssh"),
                ("user.signingkey", "key::ssh-ed25519 AAAAfake"),
                (
                    "gpg.ssh.program",
                    repo.root.path().join("fake-sign").to_str().unwrap(),
                ),
            ] {
                git_in(&directory, &["config", key, value]);
            }
            assert_eq!(agent.rebase_plain(target).unwrap(), Rebase::Rebased);
            assert_eq!(signed(), expected, "gpgsign={signing}");
        }
    }

    #[test]
    fn a_dirty_checkout_names_its_changed_files_and_where_a_rename_went() {
        let repo = TestRepo::new();
        let main = repo.directory();
        repo.write(&main, "second.txt", "2\n");
        repo.commit(&main, "second");
        git_in(&main, &["mv", "file.txt", "file with space.txt"]);
        repo.write(&main, "second.txt", "two\n");
        repo.write(&main, "untracked.txt", "new\n");
        assert_eq!(
            repo.git.changed_paths(&main).unwrap(),
            ["file with space.txt", "second.txt"]
        );
    }

    #[test]
    fn a_long_list_of_changed_files_is_cut_short() {
        let dirty = DirtyCheckout {
            directory: PathBuf::from("/repo"),
            paths: (1..=13).map(|number| format!("{number}.txt")).collect(),
        };
        assert_eq!(
            dirty.files(),
            "1.txt, 2.txt, 3.txt, 4.txt, 5.txt, 6.txt, 7.txt, 8.txt, 9.txt, 10.txt and 3 more"
        );
    }

    #[test]
    fn a_tree_is_checked_out_clean_and_build_output_stays() {
        let repo = TestRepo::new();
        let main = repo.directory();
        repo.write(&main, ".gitignore", "target/\n");
        let first = repo.commit(&main, "ignore build output");
        repo.write(&main, "file.txt", "changed\n");
        repo.write(&main, "added.txt", "added\n");
        repo.commit(&main, "second");
        let tree: GitOid = git_in(&main, &["rev-parse", "HEAD^{tree}"])
            .parse()
            .unwrap();
        let CommitId::Git(first) = first;

        let path = repo.worktree_path("check");
        repo.git.check_out_tree(&path, first).unwrap();
        assert_eq!(
            std::fs::read_to_string(path.join("file.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
        assert!(!path.join("added.txt").exists());
        assert_eq!(git_in(&path, &["rev-parse", "HEAD"]), first.to_string());
        assert_eq!(git_in(&path, &["status", "--porcelain"]), "");

        repo.write(&path, "file.txt", "edited\n");
        repo.write(&path, "stray.txt", "left behind\n");
        std::fs::create_dir(path.join("target")).unwrap();
        repo.write(&path, "target/build.o", "cached\n");
        repo.git.check_out_tree(&path, tree).unwrap();

        assert_eq!(
            std::fs::read_to_string(path.join("file.txt")).unwrap(),
            "changed\n"
        );
        assert_eq!(
            std::fs::read_to_string(path.join("added.txt")).unwrap(),
            "added\n"
        );
        assert!(!path.join("stray.txt").exists());
        assert!(path.join("target/build.o").exists());

        repo.git.check_out_tree(&path, first).unwrap();
        assert!(!path.join("added.txt").exists());
        assert_eq!(git_in(&path, &["rev-parse", "HEAD"]), first.to_string());
        assert_eq!(git_in(&path, &["status", "--porcelain"]), "");

        std::fs::remove_dir_all(&path).unwrap();
        repo.git.check_out_tree(&path, tree).unwrap();
        assert_eq!(
            std::fs::read_to_string(path.join("added.txt")).unwrap(),
            "added\n"
        );
        assert_eq!(git_in(&path, &["status", "--porcelain"]), "");
    }
}
