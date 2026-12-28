//! The commands of `wf`: `run` hands each to its module; the output helpers they share live here.

mod agent;
mod blame;
mod bundle;
mod check;
mod comment;
mod hold;
mod inbox;
mod init;
mod log;
mod owner;
mod policy;
mod rename;
mod review;
mod sandbox;
mod signed;
mod task;
mod vcs;
mod work;

pub(crate) use agent::{
    Defined, NOTHING_CREATED, change_agent, create_agent, free_name, new_agent_parser,
    save_agent_edits,
};
pub(crate) use review::{resolving, review, write_verdict};
pub(crate) use task::{
    Scope, choose_task, create_task, draft_changes, preset_priority, sorted_views,
};
pub(crate) use vcs::{
    DeviceDiff, TaskDiff, comment_work, snapshot_changes, snapshot_here, task_diff, task_work,
    uncommitted_here,
};

use std::path::Path;

use anyhow::{Context, bail};
use serde::Serialize;
use wf_core::event::Event;
use wf_core::id::{HashId, ItemId};
use wf_core::identity::DeviceKey;
use wf_core::name::Handle;
use wf_core::policy::BranchName;
use wf_core::remedy::Remedy;
use wf_core::resign::OtherDevices;
use wf_core::state::State;

use crate::cli::*;
use crate::harness;
use crate::interactive::{self, Mode};
use crate::render;
use crate::report::{Report, advised};
use crate::view::{self, Envelope};
use crate::workspace::{Movable, Workspace};
use agent::agent;
use blame::blame;
use bundle::bundle;
use check::check;
use comment::{comment, mentions, mentions_read};
use hold::{hold, resume};
use inbox::{inbox, inbox_read};
use init::init;
use log::log;
use owner::owner;
use policy::policy;
use rename::rename;
use task::task;
use wf_daemon::DataDir;
use work::work;

pub(crate) fn emit<T: Serialize>(
    json: bool,
    data: &T,
    text: impl FnOnce(&T) -> String,
) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&Envelope::new(data))?);
    } else {
        anstream::print!("{}", text(data));
    }
    Ok(())
}

/// Like [`emit`], but one JSON object per line with `--json`, so a reader can follow, and flushed
/// at once.
pub(crate) fn emit_line<T: Serialize>(
    json: bool,
    data: &T,
    text: impl FnOnce(&T) -> String,
) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string(&Envelope::new(data))?);
    } else {
        anstream::print!("{}", text(data));
    }
    std::io::Write::flush(&mut std::io::stdout())?;
    Ok(())
}

/// Like [`emit`], but long text goes through the pager when a terminal is attached.
fn emit_paged<T: Serialize>(
    json: bool,
    mode: Mode,
    data: &T,
    text: impl FnOnce(&T) -> String,
) -> anyhow::Result<()> {
    match mode {
        Mode::Interactive => interactive::page(&text(data)),
        Mode::Scripted => emit(json, data, text),
    }
}

#[derive(Serialize)]
pub struct Done {
    pub message: String,
    /// The event the command wrote; `None` when it wrote none.
    pub event: Option<String>,
    /// The session the command started; `None` when it started none.
    pub session: Option<String>,
    pub item: Option<String>,
}

fn done(json: bool, message: String, event: &Event, item: Option<ItemId>) -> anyhow::Result<()> {
    emit(
        json,
        &Done {
            message,
            event: Some(event.id().to_string()),
            session: None,
            item: item.map(|id| id.to_base32()),
        },
        |done| format!("{}\n", done.message),
    )
}

pub fn run(cli: Cli, data: DataDir, cwd: &Path) -> anyhow::Result<()> {
    let json = cli.json;
    let mode = Mode::detect(json);
    let Some(command) = cli.command else {
        return dashboard(mode, data, cwd, cli.open.as_deref());
    };
    // The commands that lead to agents starting from the target push the principal's commits.
    let movable = if matches!(
        &command,
        Command::Task(TaskCommand::Add(_) | TaskCommand::Open(_))
            | Command::Task(TaskCommand::Edit(TaskEditArgs {
                target: Some(_),
                ..
            }))
            | Command::Bundle(
                BundleCommand::Open(_)
                    | BundleCommand::Edit(BundleEditArgs {
                        target: Some(_),
                        ..
                    })
            )
            | Command::Session(SessionCommand::Start(_))
    ) {
        Movable::Both
    } else {
        Movable::Checkout
    };
    match command {
        Command::Init(args) => init(json, mode, args, data, cwd),
        Command::Join(args) => crate::network::join(json, mode, args, data, cwd),
        Command::Fork {
            command: Some(ForkCommand::Accept { id, relay }),
            ..
        } => crate::fork::accept(json, data, cwd, &id, relay.as_deref()),
        Command::Daemon(command) => crate::daemon::daemon(json, command, data),
        // `main` runs it before anything else.
        Command::GitBridge => Ok(wf_daemon::run_git_bridge()?),
        Command::Import {
            file,
            resign: false,
            other_devices_stopped: _,
        } => crate::export::import(json, &file, &data),
        Command::Import {
            file,
            resign: true,
            other_devices_stopped,
        } => {
            let other_devices = match other_devices_stopped {
                true => OtherDevices::Stopped,
                false => OtherDevices::MayRun,
            };
            crate::resign::import(json, &file, other_devices, &data, cwd)
        }
        Command::Permissions(command) => crate::permissions::permissions(json, command, cwd),
        Command::Harness(HarnessCommand::Models { harness }) => harness::models(json, &harness),
        Command::Sandbox(command) => sandbox::sandbox(json, command, &data),
        Command::Status { refold } => {
            let workspace = Workspace::open(data, cwd, refold)?;
            let checkout_targets = follow_targets(json, &workspace, Movable::Checkout);
            let machine_faults = workspace.machine_faults()?;
            let merges = workspace.merges()?;
            let waiting_on_you = view::waiting_on_you(
                workspace.state(),
                workspace.device_key(),
                view::DaemonKept {
                    held: &workspace.held_permissions()?,
                    machine_faults: &machine_faults,
                    merges: &merges,
                },
            );
            let awaited = workspace.awaited_commits()?;
            let presence = workspace.presence()?;
            let context = view::StatusContext {
                machine_faults: &machine_faults,
                merges: &merges,
                awaited: &awaited,
                own: Some(workspace.device_key()),
                presence: presence.as_ref(),
                now_ms: wf_store::now_ms(),
                daemon: workspace.follows_daemon(),
                waiting_on_you,
                refolded: refold,
                caches: workspace.cache_usage()?,
                checkout_targets,
                inbox: &workspace.state().inbox(workspace.principal()),
                removed_by: workspace.removed_by(),
                gh: gh_problem(workspace.state(), workspace.device_key()),
                untested_nono: untested_nono(&workspace),
            };
            emit(
                json,
                &view::status(
                    workspace.state(),
                    &workspace.state().dependency_graph(),
                    context,
                ),
                render::status,
            )
        }
        Command::Session(command) => {
            crate::session::session(json, mode, command, &mut open(json, movable, data, cwd)?)
        }
        Command::Work(command) => work(json, command, &mut open(json, movable, data, cwd)?),
        Command::Review(args) => review(json, mode, &mut open(json, movable, data, cwd)?, args),
        Command::Blame { blamed } => {
            blame(json, mode, &open(json, movable, data, cwd)?, cwd, &blamed)
        }
        Command::Check { names } => check(json, &open(json, movable, data, cwd)?, cwd, names),
        Command::Target(TargetCommand::Adopt { commit, target }) => {
            let workspace = &mut open(json, movable, data, cwd)?;
            adopt_target(json, workspace, target, &commit)
        }
        Command::Inbox { command: None } => inbox(json, &open(json, movable, data, cwd)?),
        Command::Inbox {
            command: Some(InboxCommand::Read { items }),
        } => inbox_read(json, &mut open(json, movable, data, cwd)?, &items),
        Command::Agent(command) => agent(json, mode, command, &mut open(json, movable, data, cwd)?),
        Command::Task(command) => task(json, mode, command, &mut open(json, movable, data, cwd)?),
        Command::Bundle(command) => {
            bundle(json, mode, command, &mut open(json, movable, data, cwd)?)
        }
        Command::Comment(args) => comment(json, mode, &mut open(json, movable, data, cwd)?, args),
        Command::Mentions {
            command: Some(MentionsCommand::Read { item, up_to }),
            ..
        } => mentions_read(json, &mut open(json, movable, data, cwd)?, &item, up_to),
        Command::Mentions {
            target: Some(target),
            command: None,
        } => mentions(json, &open(json, movable, data, cwd)?, &target),
        Command::Mentions {
            target: None,
            command: None,
        } => unreachable!("clap requires a target without a command"),
        // A preset needs no workforce.
        Command::Policy(PolicyCommand::Preset { preset }) => {
            emit(json, &policy::preset(preset), |source| source.clone())
        }
        Command::Policy(command) => policy(json, command, &mut open(json, movable, data, cwd)?),
        Command::Hold(args) => hold(json, &mut open(json, movable, data, cwd)?, args),
        Command::Resume { device } => resume(json, &mut open(json, movable, data, cwd)?, device),
        Command::Rename { name } => rename(json, &name, &mut open(json, movable, data, cwd)?),
        Command::Log(args) => log(json, mode, &mut open(json, movable, data, cwd)?, args),
        Command::Stats { command } => {
            let workspace = open(json, movable, data, cwd)?;
            let view = view::stats_view(workspace.state(), wf_store::now_ms());
            match command {
                None => emit_paged(json, mode, &view, render::stats),
                Some(StatsCommand::Agents) => {
                    emit_paged(json, mode, &view.agents, |_| render::agent_stats(&view))
                }
                Some(StatsCommand::Tasks) => {
                    emit_paged(json, mode, &view.tasks, |_| render::task_stats_table(&view))
                }
            }
        }
        Command::Export => crate::export::export(&open(json, movable, data, cwd)?),
        Command::Owner(command) => owner(json, &command, &mut open(json, movable, data, cwd)?),
        Command::Device(command) => {
            crate::devices::device(json, mode, command, open(json, movable, data, cwd)?)
        }
        Command::Members { command: None } => {
            crate::devices::members(json, &open(json, movable, data, cwd)?)
        }
        Command::Members {
            command: Some(MembersCommand::Remove(args)),
        } => crate::remove::remove_member(json, mode, open(json, movable, data, cwd)?, &args),
        Command::Fork {
            command: Some(ForkCommand::List),
            ..
        } => crate::fork::list(json, &open(json, movable, data, cwd)?),
        Command::Fork {
            args,
            command: None,
        } => crate::fork::fork(json, &mut open(json, movable, data, cwd)?, args, cwd),
        Command::Sync(args) => crate::network::sync(json, open(json, movable, data, cwd)?, args),
        Command::Invite(InviteCommand::Device(args)) => {
            crate::network::invite_device(json, &mut open(json, movable, data, cwd)?, args)
        }
        Command::Invite(InviteCommand::Member(args)) if args.replace => {
            crate::remove::replace_key(json, mode, open(json, movable, data, cwd)?, &args)
        }
        Command::Invite(InviteCommand::Member(args)) => {
            crate::network::invite_member(json, &mut open(json, movable, data, cwd)?, args)
        }
    }
}

/// Takes a rewrite of the target as the target. The principal names the commit, so that what they
/// looked at is what is adopted: the branch of wf's repository with no history in common with the
/// log, or a rewrite with history in common that they pushed to another branch of `wf`.
/// Without a `target`, it is the policy's.
fn adopt_target(
    json: bool,
    workspace: &mut Workspace,
    target: Option<BranchName>,
    revision: &str,
) -> anyhow::Result<()> {
    let target = match target {
        Some(target) => target,
        None => workspace
            .state()
            .policy()
            .context("the workforce has no policy")?
            .policy
            .merge
            .target
            .clone(),
    };
    let commit = workspace.adopt_target(&target, revision)?;
    emit(
        json,
        &Done {
            message: format!("{target} goes on from {}", commit.short()),
            event: None,
            session: None,
            item: None,
        },
        |done| format!("{}\n", done.message),
    )
}

/// The workforce of the working directory, for the commands that read or write its log, with the
/// targets of the principal's checkout and wf's brought in step as `movable` lets it. When the
/// checkout still has commits on one that agents cannot see, a line on stderr says so; never with `--json`, and never in a session.
fn open(json: bool, movable: Movable, data: DataDir, cwd: &Path) -> anyhow::Result<Workspace> {
    let workspace = Workspace::open(data, cwd, false)?;
    for apart in follow_targets(json, &workspace, movable) {
        warn_apart(json, &apart);
    }
    Ok(workspace)
}

/// Warns on stderr of commits that agents cannot see, unless with `--json`.
fn warn_apart(json: bool, apart: &view::CheckoutTarget) {
    if !json && apart.warns() {
        anstream::eprintln!(
            "{} {apart}",
            render::paint(crate::theme::warning(), "warning:")
        );
    }
}

/// Brings the targets of the principal's checkout and wf's in step as `movable` lets it, says on
/// stderr what moved, unless with `--json`, and returns how the others still stand apart.
fn follow_targets(
    json: bool,
    workspace: &Workspace,
    movable: Movable,
) -> Vec<view::CheckoutTarget> {
    workspace
        .follow_targets(movable)
        .into_iter()
        .filter_map(|followed| match followed {
            view::TargetFollowed::Moved(moved) => {
                say_moved(json, &moved);
                None
            }
            view::TargetFollowed::Apart(apart) => Some(apart),
        })
        .collect()
}

fn say_moved(json: bool, moved: &view::CheckoutMove) {
    if !json {
        anstream::eprintln!("{moved}");
    }
}

/// Says on stderr what [`Workspace::bring_target_of`] did, unless with `--json`.
fn say_brought(json: bool, brought: Option<view::TargetFollowed>) {
    match brought {
        Some(view::TargetFollowed::Moved(moved)) => say_moved(json, &moved),
        Some(view::TargetFollowed::Apart(apart)) => warn_apart(json, &apart),
        None => {}
    }
}

/// The version of nono here when wf was not tested with it, where agents run in it.
fn untested_nono(workspace: &Workspace) -> Option<wf_nono::Version> {
    use wf_daemon::machine_config::{MachineConfig, SandboxConfig};
    // A session cannot read the config, nor do anything about it.
    if workspace.session().is_some() {
        return None;
    }
    // A config that cannot be read is told of otherwise.
    let config = MachineConfig::load(&MachineConfig::path_from_env()?).ok()?;
    match config.sandbox? {
        SandboxConfig::Nono(_) => wf_nono::untested_version(&wf_nono::Machine::from_env()?),
        SandboxConfig::Off | SandboxConfig::External => None,
    }
}

/// What keeps `gh` from opening pull requests on this machine, when the policy's merge mode is
/// `origin` and `device` may make merges.
fn gh_problem(state: &State, device: DeviceKey) -> Option<view::GhProblem> {
    let policy = &state.policy()?.policy;
    let wf_core::policy::MergeMode::Origin { repository, .. } = &policy.merge.mode else {
        return None;
    };
    if !state.may_merge(device) {
        return None;
    }
    use wf_vcs::ForgeError;
    match wf_vcs::GhCli::new(repository.clone()).logged_in() {
        Ok(()) => None,
        Err(ForgeError::GhMissing) => Some(view::GhProblem::Missing),
        Err(ForgeError::NotLoggedIn) => Some(view::GhProblem::NotLoggedIn),
        Err(
            error @ (ForgeError::RepositoryUnavailable { .. }
            | ForgeError::Network { .. }
            | ForgeError::TimedOut { .. }
            | ForgeError::Spawn(_)
            | ForgeError::Gh { .. }
            | ForgeError::UnexpectedOutput { .. }),
        ) => Some(view::GhProblem::Failed {
            error: wf_daemon::explain(&error),
        }),
    }
}

/// Plain `wf`: the dashboard at a terminal. Anywhere else nobody could use it, so the help.
fn dashboard(mode: Mode, data: DataDir, cwd: &Path, open: Option<&str>) -> anyhow::Result<()> {
    match (mode, open) {
        (Mode::Interactive, _) => {}
        (Mode::Scripted, Some(id)) => {
            return Err(advised(
                "the dashboard needs a terminal",
                Remedy::run("print its events", format!("wf log --follow {id}")),
            ));
        }
        (Mode::Scripted, None) => {
            anstream::eprint!("{}", crate::cli::command().render_help().ansi());
            std::process::exit(2);
        }
    }
    let mut workspace = Workspace::open(data.clone(), cwd, false)?;
    let started = if workspace.follows_daemon() {
        None
    } else {
        // The daemon opens the store this workspace has open.
        drop(workspace);
        let started =
            crate::daemon::spawn_daemon(crate::daemon::this_wf()?, Default::default(), &data)?;
        workspace = Workspace::open(data, cwd, false)?;
        if !workspace.follows_daemon() {
            return Err(advised(
                "the daemon stopped as the dashboard started it",
                Remedy::run("see why", "wf daemon log"),
            ));
        }
        Some(started)
    };
    let open = open.map(|text| workspace.resolve_item(text)).transpose()?;
    crate::dashboard::run(&mut workspace, open, started)
}

fn handle_from_environment() -> Handle {
    std::env::var("USER")
        .ok()
        .map(|user| user.to_lowercase().replace([' ', '.'], "-"))
        .and_then(|user| Handle::new(user).ok())
        .unwrap_or_else(|| Handle::new("me").expect("a valid handle"))
}

/// The command line of the first of `names` that is set and not empty, else `default`.
pub(crate) fn command_line_from_environment(names: &[&str], default: &str) -> String {
    names
        .iter()
        .find_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| default.to_string())
}

/// Run `command_line` as git runs its editor and pager: through `/bin/sh` (git's default
/// `SHELL_PATH`, so it works with any `PATH`), with `arguments` appended, so quoting and paths
/// with spaces work.
///
/// `ctrl+c` reaches the shell too, and is meant for what it runs: the shell catches it, as one that
/// stays in between (dash does, bash does not) would end by it and leave its program running.
pub(crate) fn shell_command(command_line: &str, arguments: &[&Path]) -> std::process::Command {
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!("trap : INT; {command_line} \"$@\""))
        .arg("sh")
        .args(arguments);
    command
}

pub(crate) fn edit_in_editor(initial: &str, suffix: &str) -> anyhow::Result<String> {
    let editor = command_line_from_environment(&["VISUAL", "EDITOR"], "vi");
    let file = tempfile::Builder::new().suffix(suffix).tempfile()?;
    std::fs::write(file.path(), initial)?;
    let status = shell_command(&editor, &[file.path()])
        .status()
        .with_context(|| format!("starting editor `{editor}`"))?;
    if !status.success() {
        bail!("editor `{editor}` failed; nothing was changed");
    }
    Ok(std::fs::read_to_string(file.path())?)
}

const ERROR_MARKER: &str = "wf-error:";

/// Edit `initial` in the editor until `parse` accepts it. When it does not, the editor reopens
/// with the text and the error as a comment (`#` for TOML, `<!-- -->` for markdown). Leaving the
/// text as it was shown gives up with the error.
pub(crate) fn edit_until_valid<T>(
    initial: &str,
    suffix: &str,
    parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    edit_until_valid_with(
        |shown| edit_in_editor(shown, suffix),
        initial,
        suffix,
        parse,
    )
}

fn edit_until_valid_with<T>(
    mut edit: impl FnMut(&str) -> anyhow::Result<String>,
    initial: &str,
    suffix: &str,
    parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let toml_marker = format!("# {ERROR_MARKER}");
    let markdown_marker = format!("<!-- {ERROR_MARKER}");
    let mut shown = initial.to_string();
    loop {
        let edited = edit(&shown)?;
        let mut text = edited
            .lines()
            .filter(|line| !line.starts_with(&toml_marker) && !line.starts_with(&markdown_marker))
            .collect::<Vec<_>>()
            .join("\n");
        if edited.ends_with('\n') {
            text.push('\n');
        }
        let error = match parse(&text) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if edited == shown && shown != initial {
            return Err(error.context("the text is still invalid; nothing was changed"));
        }
        let message = Report::of(&error).line();
        let comment = if suffix == ".toml" {
            message
                .lines()
                .map(|line| format!("{toml_marker} {line}\n"))
                .collect::<String>()
        } else {
            format!(
                "{markdown_marker} {} -->\n",
                message.replace('\n', " ").replace("-->", "--")
            )
        };
        if !text.ends_with('\n') {
            text.push('\n');
        }
        shown = text + &comment;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_variables_fall_back() {
        assert_eq!(
            command_line_from_environment(&["WF_TEST_UNSET_A", "WF_TEST_UNSET_B"], "vi"),
            "vi"
        );
    }

    #[test]
    fn commands_run_through_the_shell_with_the_argument_appended() {
        let output = shell_command("printf '%s|' --flag", &[Path::new("a file")])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "--flag|a file|");
    }

    type Shown = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

    fn scripted(edits: &[&str]) -> (Shown, impl FnMut(&str) -> anyhow::Result<String>) {
        let shown: Shown = std::rc::Rc::default();
        let mut edits = edits
            .iter()
            .map(|edit| edit.to_string())
            .collect::<Vec<_>>();
        edits.reverse();
        let record = std::rc::Rc::clone(&shown);
        let edit = move |text: &str| {
            record.borrow_mut().push(text.to_string());
            Ok(edits.pop().expect("an edit left"))
        };
        (shown, edit)
    }

    fn parse_number(text: &str) -> anyhow::Result<u32> {
        text.trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("not a number"))
    }

    #[test]
    fn invalid_text_reopens_with_the_error_as_a_comment() {
        let (shown, edit) = scripted(&["abc\n", "42\n# wf-error: not a number\n"]);
        let value = edit_until_valid_with(edit, "1\n", ".toml", parse_number).unwrap();
        assert_eq!(value, 42);
        assert_eq!(shown.borrow()[1], "abc\n# wf-error: not a number\n");
    }

    #[test]
    fn markdown_gets_a_single_line_comment() {
        let (shown, edit) = scripted(&["abc\n", "7\n"]);
        edit_until_valid_with(edit, "1\n", ".md", parse_number).unwrap();
        assert_eq!(shown.borrow()[1], "abc\n<!-- wf-error: not a number -->\n");
    }

    #[test]
    fn leaving_invalid_text_unchanged_gives_up() {
        let (_, edit) = scripted(&["abc\n", "abc\n# wf-error: not a number\n"]);
        let error = edit_until_valid_with(edit, "1\n", ".toml", parse_number).unwrap_err();
        assert!(format!("{error:#}").contains("still invalid"));
    }

    #[test]
    fn only_the_appended_comment_lines_are_removed() {
        let (_, edit) = scripted(&["x\n"]);
        let kept = std::cell::RefCell::new(String::new());
        edit_until_valid_with(edit, "1\n", ".md", |text| {
            *kept.borrow_mut() = text.to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(*kept.borrow(), "x\n");

        let (_, edit) =
            scripted(&["mentions wf-error: here\n<!-- wf-error: old -->\n# wf-error: old\n"]);
        edit_until_valid_with(edit, "1\n", ".md", |text| {
            *kept.borrow_mut() = text.to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(*kept.borrow(), "mentions wf-error: here\n");
    }
}
