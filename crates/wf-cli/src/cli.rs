use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::time::Duration;

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{ArgGroup, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use wf_core::autonomy::{Autonomy, PermissionMode, StartMode};
use wf_core::graph::Readiness;
use wf_core::item::Priority;
use wf_core::name::{
    AgentName, CommandName, HarnessName, Label, RecoveryLevelName, Requirement, ReviewLevelName,
    ReviewStepName,
};
use wf_core::policy::{BranchName, BranchNameError};
use wf_core::session::AgentRole;
use wf_core::shown::ShownState;

/// The most columns a line of help takes: the default width of most terminals. Clap wraps at it,
/// except for the list of commands in `wf --help`, whose texts have to be short enough.
const HELP_WIDTH: usize = 80;

#[derive(Parser)]
#[command(
    name = "wf",
    max_term_width = HELP_WIDTH,
    // Set by `build.rs`: the version and the commit.
    version = env!("WF_VERSION"),
    about = "Coordination for coding agents and their principals\n\n\
             Plain `wf` at a terminal opens the dashboard: what waits on you,\n\
             who works on what, tasks and agents."
)]
pub struct Cli {
    /// Print machine-readable output with a versioned schema.
    #[arg(long, global = true)]
    pub json: bool,

    /// Open the dashboard on this task or bundle, named by the start of its id.
    #[arg(long, value_name = "ID")]
    pub open: Option<String>,

    // `None` opens the dashboard at a terminal and prints the help otherwise.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// A line of a file: `src/main.rs:42`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLine {
    pub file: PathBuf,
    /// Counted from 1.
    pub line: NonZeroU32,
}

impl std::str::FromStr for FileLine {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.rsplit_once(':')
            .filter(|(file, _)| !file.is_empty())
            .and_then(|(file, line)| {
                Some(Self {
                    file: file.into(),
                    line: line.parse().ok()?,
                })
            })
            .ok_or_else(|| "give a file and a line, such as `src/main.rs:42`".to_owned())
    }
}

/// What `wf blame` is asked about.
#[derive(Clone, Debug)]
pub enum Blamed {
    Line(FileLine),
    /// What git takes for a commit: a hash, the start of one, a branch.
    Commit(String),
}

impl std::str::FromStr for Blamed {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.contains(':') {
            text.parse().map(Self::Line)
        } else {
            Ok(Self::Commit(text.to_owned()))
        }
    }
}

/// How the commands are grouped in `wf --help`, a blank line between groups. Clap lists
/// subcommands in one flat block.
const COMMAND_GROUPS: &[&[&str]] = &[
    &[
        "init", "status", "rename", "policy", "log", "stats", "export", "import", "members",
        "fork", "target",
    ],
    &[
        "task", "bundle", "comment", "mentions", "review", "check", "blame", "inbox",
    ],
    &[
        "agent",
        "harness",
        "sandbox",
        "session",
        "work",
        "permissions",
        "hold",
        "resume",
    ],
    &["daemon", "sync", "invite", "join", "owner", "device"],
];

/// The command line, with the commands of `wf --help` in groups.
pub fn command() -> clap::Command {
    let command = Cli::command();
    let styles = command.get_styles().clone();
    let heading = styles.get_header();
    let literal = styles.get_literal();
    let width = COMMAND_GROUPS
        .iter()
        .flat_map(|names| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or_default();
    let mut template = format!(
        "{{about}}\n\n{heading}Usage:{heading:#} {{usage}}\n\n{heading}Commands:{heading:#}"
    );
    for names in COMMAND_GROUPS {
        template.push('\n');
        for name in *names {
            let about = command
                .find_subcommand(name)
                .and_then(|subcommand| subcommand.get_about())
                .map(|about| about.to_string())
                .unwrap_or_default();
            let about = about.lines().next().unwrap_or_default();
            template.push_str(&format!("  {literal}{name:<width$}{literal:#}  {about}\n"));
        }
    }
    template.push_str(&format!(
        "\n{heading}Options:{heading:#}\n{{options}}{{after-help}}"
    ));
    command.help_template(template)
}

/// Parses the arguments of this process, and exits with help or an error as clap does.
pub fn parse() -> Cli {
    let mut matches = command().get_matches();
    let cli = Cli::from_arg_matches_mut(&mut matches)
        .unwrap_or_else(|error| error.format(&mut command()).exit());
    // `args_conflicts_with_subcommands` would refuse `--json` with a command as well.
    if cli.open.is_some() && cli.command.is_some() {
        command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "`--open` opens the dashboard on a task or bundle and takes no command",
            )
            .exit();
    }
    cli
}

#[derive(Subcommand)]
pub enum Command {
    /// Create a workforce for the current directory.
    Init(InitArgs),
    /// Manage agent definitions.
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Create and manage tasks: what sessions work on.
    #[command(subcommand)]
    Task(TaskCommand),
    /// Plan, run and follow tasks as one: bundles.
    #[command(subcommand)]
    Bundle(BundleCommand),
    /// Tell why a line of code is there, or which task a commit is from.
    ///
    /// Goes from the line's commit to the task that brought it in, to the reports of the session
    /// that wrote it, and to the passage of the session's transcript where it was written. Says
    /// how far it got when it cannot tell all of it.
    ///
    /// For code that is no longer there, give a commit that had or removed it, as `git log --
    /// <file>` lists them: it tells the task that brought the commit in, and the reports.
    Blame {
        /// A line, such as `src/main.rs:42`, in the file as it is in the checkout; or a commit.
        #[arg(value_name = "FILE:LINE|COMMIT")]
        blamed: Blamed,
    },
    /// Comment on a task or a bundle.
    ///
    /// Without text, opens the editor when run at a terminal.
    Comment(CommentArgs),
    /// Show where a principal or agent is mentioned, or mark it read.
    ///
    /// `wf mentions read` marks the mentions on a task or bundle read.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Mentions {
        /// `@ada` or `@ada/coder`
        #[arg(required = true)]
        target: Option<String>,
        #[command(subcommand)]
        command: Option<MentionsCommand>,
    },
    /// Give the workforce another name. Only an owner can.
    ///
    /// The workforce keeps its id, tasks, bundles, members and devices; every device shows the new name
    /// once it has synced. Of two renames made at once, the later one wins everywhere.
    Rename {
        /// The new name.
        name: String,
    },
    /// Pause work on the workforce, or with `--device` on a machine.
    ///
    /// Tasks are left as they are. While a hold stands, no dispatcher starts a session in any role
    /// or wakes a parked one where it covers. Running sessions go on until they end, approved work
    /// still merges, and `wf session start` still starts one. `wf resume` lifts it.
    Hold(HoldArgs),
    /// Lift every hold on the workforce, or with `--device` on a machine.
    ///
    /// Work goes on once no hold covers it any more.
    Resume {
        /// Lift the holds on this machine, or on the one named: its name or the start of its key,
        /// as `wf device list` shows them.
        #[arg(long, num_args = 0..=1, value_name = "DEVICE")]
        device: Option<Option<String>>,
    },
    /// Show or change the policy.
    #[command(subcommand)]
    Policy(PolicyCommand),
    /// Print every event of the log, verified.
    Log(LogArgs),
    /// What the work took and used: this week, in total and by agent.
    ///
    /// On one screen: how this week went, how much of its work failed or was sent back, and what
    /// all sessions used; then a line for each agent, the highest cost first: its cost, with a bar
    /// against the most expensive agent's, its time in turns, with a bar that splits it into model
    /// and tools, and its sessions. Without a cost, or with costs in several currencies, the time
    /// in turns orders the agents and draws their first bar. Costs are the harness's estimates. A
    /// `*` marks what leaves something out, and a footnote says what. `wf stats agents` and `wf
    /// stats tasks` print the full tables; `--json` prints both with the figures of the workforce.
    Stats {
        #[command(subcommand)]
        command: Option<StatsCommand>,
    },
    /// Start agents on tasks, and watch, stop or answer their sessions.
    #[command(subcommand)]
    Session(SessionCommand),
    /// Commands for agents, run inside a session.
    #[command(subcommand)]
    Work(WorkCommand),
    /// Give a verdict on the submitted work of a task.
    Review(ReviewArgs),
    /// Run the policy's checks on this checkout as it is.
    ///
    /// In the sandbox of checks, as they run before a merge: `wf check` before `wf work submit`,
    /// `wf check clippy` for one.
    Check {
        /// The checks to run, by their names in the policy. Defaults to all of them.
        names: Vec<CommandName>,
    },
    /// What waits on you: blockers, reviews, merges, permission requests.
    Inbox {
        #[command(subcommand)]
        command: Option<InboxCommand>,
    },
    /// Try out how this machine decides agents' permission requests.
    #[command(subcommand)]
    Permissions(PermissionsCommand),
    /// The agent harnesses this machine can start.
    #[command(subcommand)]
    Harness(HarnessCommand),
    /// What agents and checks on this machine are confined with.
    #[command(subcommand)]
    Sandbox(SandboxCommand),
    /// The target branch in wf's repository.
    #[command(subcommand)]
    Target(TargetCommand),
    /// Exchange events with the other devices of the workforce.
    Sync(SyncArgs),
    /// Start, stop or run the background process of this machine.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Invite another machine of yours, or a new member.
    #[command(subcommand)]
    Invite(InviteCommand),
    /// Bind this machine to a workforce with an invite code.
    Join(JoinArgs),
    /// Make a member an owner, or take the role back. For the founder.
    ///
    /// An owner sets the policy, renames the workforce and invites members, as the founder does. Only
    /// the founder adds and removes owners.
    #[command(subcommand)]
    Owner(OwnerCommand),
    /// List and describe the machines bound to the workforce.
    #[command(subcommand)]
    Device(DeviceCommand),
    /// List the members, with their roles and machines, or remove one.
    Members {
        #[command(subcommand)]
        command: Option<MembersCommand>,
    },
    /// Fork the workforce: for a lost founder key, or to split up.
    ///
    /// Starts a new workforce from this one.
    #[command(args_conflicts_with_subcommands = true)]
    Fork {
        #[command(flatten)]
        args: ForkArgs,
        #[command(subcommand)]
        command: Option<ForkCommand>,
    },
    /// Summarize the workforce.
    Status {
        /// Ignore the snapshot and fold the whole log again.
        #[arg(long)]
        refold: bool,
    },
    /// Print the log as JSON lines, for backups and for `jq`.
    ///
    /// Every event of the log, one per line.
    Export,
    /// Add the events of a file `wf export` wrote to this machine.
    ///
    /// They go into the store of their workforce on this machine, which is created if there is
    /// none. The daemon must not run.
    ///
    /// With `--resign`, the export of an older wf, whose events this one does not read, becomes a
    /// new workforce: every event is signed again by this device, under a new genesis signed with
    /// the founder's principal key, which this machine must have. Ids change: a map of the old to
    /// the new is written beside the new store, and the repositories, branches and transcripts of
    /// this machine are moved over. Invites, binds, other devices and a fork's link to its parent
    /// are left out. Sessions that have not ended end as interrupted, and the tasks they worked on
    /// are open again. The old workforce's directory is left as it was.
    Import {
        /// The file `wf export` wrote.
        file: PathBuf,
        /// Sign the export of an older wf again as a new workforce.
        #[arg(long)]
        resign: bool,
        /// Your daemons on other devices are stopped: also end the sessions of those devices that
        /// have not ended. Commits that are only there stay there.
        #[arg(long, requires = "resign")]
        other_devices_stopped: bool,
    },
    /// What `git fetch` runs to reach another device through the daemon: pipes its input and
    /// output to the socket the daemon handed git for the fetch, as descriptor 3.
    #[command(hide = true)]
    GitBridge,
}

#[derive(Args)]
pub struct HoldArgs {
    /// Hold only this machine, or the one named: its name or the start of its key, as `wf device
    /// list` shows them. Other machines go on. Only its principal holds a machine.
    #[arg(long, num_args = 0..=1, value_name = "DEVICE")]
    pub device: Option<Option<String>>,
    /// Why, for whoever sees the hold.
    #[arg(long)]
    pub note: Option<String>,
    /// Also stop the live sessions of this machine that the hold covers, as `wf session stop`
    /// does, but without a blocker on their tasks: the hold keeps them until `wf resume`.
    #[arg(long)]
    pub stop: bool,
}

#[derive(Args)]
pub struct LogArgs {
    /// Print the whole log, then the events as they arrive, until interrupted: one line for
    /// each thing an event did, as the dashboard shows them, instead of the table. With
    /// `--json`, one object per line in that form, instead of one object for the log.
    #[arg(long, short)]
    pub follow: bool,
    /// Print only the events of this task or bundle, named by the start of its id.
    #[arg(value_name = "ID")]
    pub item: Option<String>,
}

#[derive(Subcommand)]
pub enum PermissionsCommand {
    /// Run the deciders of the machine config on a permission request.
    ///
    /// The request is given as JSON on stdin, as hooks get it, or made up around a command.
    Test {
        /// A shell command the request asks to run.
        #[arg(long)]
        command: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum TargetCommand {
    /// Take a rewrite of the target branch as the target.
    ///
    /// A rewrite that keeps the older history and replaces what came after (a `git filter-branch`
    /// of the last commits, a rebase that drops a leaked secret): push it to another branch of
    /// `wf`, such as `git push wf rewrite`, and adopt that branch. Pushed to the target itself it
    /// is refused, and written there directly it is taken for a push that lost to the log.
    ///
    /// A rewrite of the whole history, written to the target in wf's repository: it shares no
    /// history with the tip the log names, no merge starts, and `wf inbox` names both. Adopt the
    /// commit the target is at.
    ///
    /// The log then goes on from the rewrite, and the other devices move their target to it.
    Adopt {
        /// The rewrite: a commit or branch of wf's repository, or the commit `wf inbox` names.
        commit: String,
        /// The target branch it rewrites, if not the policy's: that of a task that is not
        /// finished.
        #[arg(long, value_name = "BRANCH", value_parser = branch_name)]
        target: Option<BranchName>,
    },
}

#[derive(Subcommand)]
pub enum HarnessCommand {
    /// List the models a harness offers, for `wf agent add --model`.
    ///
    /// Starts the harness to ask it.
    Models {
        /// `claude-code`, `opencode`, `codex` or `gemini-cli`.
        harness: HarnessName,
    },
}

#[derive(Subcommand)]
pub enum SandboxCommand {
    /// Set up the sandbox of this machine: `[sandbox]` in the machine config.
    ///
    /// Agents, judges and checks then run in nono (https://nono.sh), which has to be installed.
    /// What `[sandbox]` said before is shown. Afterwards the sandbox is tried out, as `wf sandbox
    /// check` does.
    Init,
    /// Try the sandbox out, as the daemon does before it starts agents in it, with every nono
    /// profile the machine config names.
    ///
    /// Finds a sandbox that is not set up right. It does not prove that an agent cannot get out.
    Check,
    /// Runs inside the sandbox that is tried out.
    #[command(hide = true, override_usage = "wf sandbox probe-inside [OPTIONS]")]
    ProbeInside(ProbeInsideArgs),
}

#[derive(Args)]
pub struct ProbeInsideArgs {
    /// Its directory, where it writes its report.
    #[arg(long)]
    directory: std::path::PathBuf,
    /// A file it must not read.
    #[arg(long)]
    secret: std::path::PathBuf,
    /// A file it must not write.
    #[arg(long)]
    outside: std::path::PathBuf,
    /// The socket of the daemon.
    #[arg(long)]
    socket: Option<std::path::PathBuf>,
    /// A socket it must not reach.
    #[arg(long)]
    other_socket: std::path::PathBuf,
    /// The directory of its harness.
    #[arg(long)]
    harness_home: Option<std::path::PathBuf>,
    /// Try a direct connection to the internet.
    #[arg(long)]
    internet: bool,
}

impl From<ProbeInsideArgs> for wf_daemon::sandbox::InsideProbe {
    fn from(args: ProbeInsideArgs) -> Self {
        Self {
            directory: args.directory,
            harness_home: args.harness_home,
            socket: args.socket,
            other_socket: args.other_socket,
            secret: args.secret,
            outside: args.outside,
            internet: args.internet,
        }
    }
}

#[derive(Args)]
#[command(group(ArgGroup::new("verdict").required(true).args(["approve", "request_changes", "escalate"])))]
pub struct ReviewArgs {
    /// The task, by the start of its id. Defaults to that of your review session.
    pub task: Option<String>,
    /// The work is good as it is.
    #[arg(long)]
    pub approve: bool,
    /// The work needs changes. The task goes back to open for the next session.
    #[arg(long)]
    pub request_changes: bool,
    /// The principal has to decide. Only for agents.
    #[arg(long)]
    pub escalate: bool,
    /// Why, for whoever works on it next or decides after you.
    #[arg(long)]
    pub note: Option<String>,
}

#[derive(Subcommand)]
pub enum WorkCommand {
    /// The first prompt of this session: what to do and how to report.
    Brief,
    /// The work is finished: end the session and hand its commits on.
    Submit {
        /// What the next reader should know.
        #[arg(long)]
        note: Option<String>,
        /// The message of the one commit the work lands as, for a policy with
        /// `landing = "squash"`: a subject, an empty line and why. With `mode = "origin"` and
        /// `task_reference = "omitted"` it is also the title and text of the pull request. The
        /// history keeps it, so it says what the change does, not how the work went.
        #[arg(long)]
        message: Option<String>,
    },
    /// Give up: end the session so the task can be picked up again.
    Release {
        /// Why, for whoever picks it up.
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SessionCommand {
    /// Start an agent on a task, in its own clone of the repository. Needs the daemon.
    Start(SessionStartArgs),
    /// List the sessions, live ones first.
    List {
        /// Only the sessions that have not ended, parked ones included.
        #[arg(long)]
        live: bool,
    },
    /// Show one session.
    Show {
        /// The start of a session id. Without one, pick at a terminal.
        session: Option<String>,
    },
    /// Stop a live session of this machine, and hold its task with a blocker.
    ///
    /// No session starts on what was stopped until a comment resolves the blocker: `wf comment
    /// <id> "..." --resolve <blocker>`. The next session reads the comment in its brief.
    Stop {
        /// The start of a session id. Without one, pick at a terminal.
        session: Option<String>,
        /// Why, for the blocker.
        #[arg(long)]
        note: Option<String>,
    },
    /// Let a session do what it asked permission for.
    Allow {
        /// The start of a session id. Without one, pick at a terminal.
        session: Option<String>,
    },
    /// Refuse what a session asked permission for.
    Deny {
        /// The start of a session id. Without one, pick at a terminal.
        session: Option<String>,
    },
    /// Print a transcript and follow it while the agent is still writing.
    Watch(SessionWatchArgs),
}

#[derive(Args)]
pub struct SessionStartArgs {
    /// The task, by the start of its id. Without one, pick at a terminal.
    pub task: Option<String>,
    /// One of your agents, as listed by `wf agent list`. Defaults to the policy's `default_agent`.
    #[arg(short, long)]
    pub agent: Option<AgentName>,
    /// The review step to take, when the task awaits a review with several steps open. Without
    /// one, pick at a terminal.
    #[arg(short, long)]
    pub step: Option<ReviewStepName>,
    /// Follow the transcript right after starting. Quitting the watch leaves the session running.
    #[arg(long)]
    pub watch: bool,
    /// Show all tool output and diff lines when watching.
    #[arg(long, requires = "watch")]
    pub full: bool,
    /// Use plain text layout without markdown rendering or color when watching.
    #[arg(long, requires = "watch")]
    pub raw: bool,
}

#[derive(Args)]
pub struct SessionWatchArgs {
    /// The start of a session id, or of a task id for its latest session. Without one, pick at
    /// a terminal.
    pub session: Option<String>,
    /// Print what is there and stop, instead of waiting for more.
    #[arg(long)]
    pub no_follow: bool,
    /// Print only from the block of tool calls with this snapshot to the end of its turn, as
    /// `wf blame` names it.
    #[arg(long, value_name = "SNAPSHOT")]
    pub at: Option<String>,
    /// Show all tool output and diff lines.
    #[arg(long)]
    pub full: bool,
    /// Use plain text layout without markdown rendering or color.
    #[arg(long)]
    pub raw: bool,
}

#[derive(Args)]
pub struct SyncArgs {
    /// Keep listening for other devices until interrupted.
    #[arg(long)]
    pub serve: bool,
    /// Use this relay server instead of the default ones.
    #[arg(long, value_name = "URL")]
    pub relay: Option<String>,
}

#[derive(Args)]
pub struct ForkArgs {
    /// A device (its name or the start of its key) or a member (`@handle` or the start of their
    /// key, as `wf members` shows it) the fork leaves out.
    #[arg(long = "exclude", value_name = "DEVICE|@MEMBER|KEY")]
    pub exclude: Vec<String>,
    /// Found the fork with a new principal key, for when a lost machine held yours.
    #[arg(long)]
    pub new_principal: bool,
    /// The name of the new workforce. Defaults to the old name and "(fork)".
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(Subcommand)]
pub enum StatsCommand {
    /// Every agent that had sessions, and what they used.
    ///
    /// Its sessions and those that failed, tokens, estimated cost, time in turns, how much of it
    /// the model and the tools took, and tool calls with those that failed. In the order of
    /// `wf stats`: the highest cost first.
    Agents,
    /// Every task that had sessions, archived ones included.
    ///
    /// Its sessions, submissions, change requests, the time from its first work session to done,
    /// and the tokens and estimated cost of its sessions, the most submissions first. At a
    /// terminal, titles are cut to its width.
    Tasks,
}

#[derive(Subcommand)]
pub enum InboxCommand {
    /// Mark drafts, and the mentions on tasks and bundles, read: seen, and nothing to do now.
    ///
    /// They leave the inbox on every device of yours. A draft stays a draft and does not come
    /// back; a mention written later still waits. Opening or showing a task or bundle does not
    /// mark it read. To mark only some of the mentions read, use `wf mentions read --up-to`.
    Read {
        /// The tasks and bundles, by the start of their ids.
        #[arg(required = true, value_name = "ID")]
        items: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum MentionsCommand {
    /// Mark the mentions on a task or bundle read, without answering them.
    ///
    /// They leave the inbox on every device of yours; a mention written later still waits.
    /// Opening or showing the task or bundle does not mark them read.
    Read {
        /// The task or bundle, by the start of its id.
        #[arg(value_name = "ID")]
        item: String,
        /// The comment to mark them read up to, that one included. Defaults to the newest
        /// mention waiting on it.
        #[arg(long, value_name = "COMMENT")]
        up_to: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ForkCommand {
    /// Follow a fork this device is a member of.
    ///
    /// Takes the fork in and uses it in this directory.
    Accept {
        /// The id of the new workforce, as shown by `wf status` or `wf fork list`.
        id: String,
        /// Use this relay server instead of the default ones.
        #[arg(long, value_name = "URL")]
        relay: Option<String>,
    },
    /// Show what this workforce was forked from and the forks announced in it.
    List,
}

#[derive(Subcommand)]
pub enum DaemonCommand {
    /// Start the daemon in the background.
    Start(DaemonArgs),
    /// Stop the daemon. Its sessions stop with it, and the next daemon resumes them.
    Stop,
    /// Stop the daemon if it runs, then start this `wf` in the background.
    ///
    /// A rebuilt `wf` takes over: the new daemon is the one that runs this command's binary.
    Restart(DaemonArgs),
    /// Whether the daemon of this machine runs, and where it logs.
    Status,
    /// Show the log of this machine's daemon in a pager.
    Log,
    /// Run the daemon in this terminal until it is interrupted.
    Run(DaemonArgs),
}

#[derive(Args, Default)]
pub struct DaemonArgs {
    /// Use this relay server instead of the default ones.
    #[arg(long, value_name = "URL")]
    pub relay: Option<String>,
    /// Neither relays nor address lookup: for tests.
    #[arg(long, hide = true)]
    pub no_network: bool,
}

#[derive(Subcommand)]
pub enum InviteCommand {
    /// Print a code to add a device of yours. Needs your principal key.
    Device(InviteDeviceArgs),
    /// Print a code to add a new member, a principal of their own, and their first machine.
    ///
    /// Only an owner invites a member. Needs your principal key. Members trust each other: a new
    /// one can read all code, every transcript and work not committed yet.
    ///
    /// With `--replace`, a member whose principal key was lost or stolen goes on with a new one.
    Member(InviteMemberArgs),
}

#[derive(Subcommand)]
pub enum OwnerCommand {
    /// Make a member an owner. Needs the founder's principal key.
    Add {
        /// The member, such as `@bob`.
        member: String,
    },
    /// Take the role of an owner back; they stay a member. Needs the founder's principal key.
    ///
    /// What they wrote as an owner and this machine has not seen yet does not count: policies,
    /// renames and member invites. Run `wf sync` first to keep it.
    Remove {
        /// The owner, such as `@bob`.
        member: String,
    },
}

#[derive(Subcommand)]
pub enum MembersCommand {
    /// Remove a member with all their machines. For owners.
    ///
    /// Syncs first, so that as much as possible of what they wrote counts, and asks at a terminal.
    /// The sessions of their agents end, blockers that wait on them wait on the owners, and no
    /// device that knows of the removal answers their machines. Their tasks and comments stay, under
    /// their handle. Only the founder removes an owner, and nobody the founder. Needs your principal
    /// key. It cannot be undone. Take their access to the origin and to shared logins away yourself.
    Remove(MemberRemoveArgs),
}

#[derive(Args)]
pub struct MemberRemoveArgs {
    /// The member, such as `@bob`, or the start of their key, as `wf members` shows them.
    pub member: String,
    /// Use this relay server instead of the default ones. The daemon has its own network, so
    /// this only matters while it is stopped.
    #[arg(long, value_name = "URL")]
    pub relay: Option<String>,
}

#[derive(Args)]
pub struct InviteDeviceArgs {
    /// How long the code works, such as `24h` or `30m`.
    #[arg(long, default_value = "24h")]
    pub expires: humantime::Duration,
}

#[derive(Args)]
pub struct InviteMemberArgs {
    /// The handle of the new member, such as `bob` or `@bob`; with `--replace` that of the member,
    /// or the start of their key.
    pub handle: String,
    /// Replace the principal key of this member, which was lost or stolen.
    ///
    /// Removes the key at once, as `wf members remove` does, with all their machines: it syncs
    /// first and asks at a terminal. Whoever joins with the code has a new key and goes on as this
    /// member, with their handle, agents and blockers. Works for a member who was removed too. Only
    /// the founder replaces the key of an owner, and for that of the founder it takes `wf fork`.
    #[arg(long)]
    pub replace: bool,
    /// How long the code works, such as `24h` or `30m`.
    #[arg(long, default_value = "24h")]
    pub expires: humantime::Duration,
    /// With `--replace`, use this relay server instead of the default ones. The daemon has its own
    /// network, so this only matters while it is stopped.
    #[arg(long, value_name = "URL", requires = "replace")]
    pub relay: Option<String>,
}

#[derive(Subcommand)]
pub enum DeviceCommand {
    /// List the machines bound to the workforce.
    List,
    /// Change what this machine says about itself.
    Edit(DeviceEditArgs),
    /// Remove a machine that was lost, sold or replaced.
    ///
    /// Syncs first, so that as much as possible of what the machine wrote counts, and asks at a
    /// terminal. Its sessions end, other machines can take its tasks, and no device that knows of
    /// the removal answers it. Needs your principal key. If the machine held a copy of a principal
    /// key, that key can add machines again: replace it with `wf invite member <handle> --replace`,
    /// or for the founder's key fork the workforce. A removed machine joins again only with a new
    /// invite.
    Remove(DeviceRemoveArgs),
    /// Print a git allowed-signers file of the workforce's devices.
    ///
    /// It checks the merges they sign: `wf device allowed-signers > .git/allowed_signers`, then
    /// `git config gpg.ssh.allowedSignersFile .git/allowed_signers`.
    AllowedSigners,
}

#[derive(Args)]
pub struct DeviceRemoveArgs {
    /// The name of the machine or the start of its key, as `wf device list` shows them.
    pub device: String,
    /// Use this relay server instead of the default ones. The daemon has its own network, so
    /// this only matters while it is stopped.
    #[arg(long, value_name = "URL")]
    pub relay: Option<String>,
}

/// Fields that are given replace the current value.
#[derive(Args)]
pub struct DeviceEditArgs {
    /// The name of this machine, shown by `wf device list`.
    #[arg(long)]
    pub name: Option<String>,
    /// Replaces what the machine has, such as `gpu`; tasks and review steps that require it can
    /// run here. Its detected `os:` and `arch:` stay, unless others are given.
    #[arg(long)]
    pub hardware: Option<String>,
    /// How many agent sessions this machine should run concurrently at most.
    #[arg(long)]
    pub max_sessions: Option<u32>,
    /// Replaces the agents of this machine: `coder=2`. Repeat for several.
    #[arg(long = "agent", value_name = "NAME=SESSIONS")]
    pub agents: Vec<String>,
}

#[derive(Args)]
pub struct JoinArgs {
    /// The `wfi2...` code printed by `wf invite device` or `wf invite member`.
    pub code: String,
    /// A name for this machine. Asked for at a terminal when left out.
    #[arg(long)]
    pub name: Option<String>,
    /// How many agent sessions this machine may run at once.
    #[arg(long, default_value_t = 1)]
    pub max_sessions: u32,
    /// An agent this machine can run and how many sessions of it, as `coder=2`.
    #[arg(long = "agent", value_name = "NAME=SESSIONS")]
    pub agents: Vec<String>,
    /// What the machine has, such as `gpu`, beside its detected `os:` and `arch:`, which others
    /// given here replace.
    #[arg(long)]
    pub hardware: Option<String>,
    /// Use this relay server instead of the default ones.
    #[arg(long, value_name = "URL")]
    pub relay: Option<String>,
}

#[derive(Args)]
pub struct CommentArgs {
    /// The task or bundle to comment on, by the start of its id. Without one, pick a task at a
    /// terminal.
    #[arg(value_name = "ID")]
    pub item: Option<String>,
    /// What to say; `#id` refers to a task or bundle and `@handle` mentions someone.
    pub text: Vec<String>,
    /// Write the comment in `$VISUAL` or `$EDITOR`, starting from the text given.
    #[arg(long)]
    pub edit: bool,
    /// A blocker: the work cannot start or continue until it is resolved.
    #[arg(long, conflicts_with = "request_change")]
    pub block: bool,
    /// A change request: the work has to do this before it is submitted.
    #[arg(long)]
    pub request_change: bool,
    /// Resolve this blocker or change request; repeat for several.
    #[arg(long, value_name = "COMMENT")]
    pub resolve: Vec<String>,
    /// Resolve every open blocker of the task.
    #[arg(long)]
    pub resolve_blockers: bool,
    /// Resolve every open change request of the task.
    #[arg(long)]
    pub resolve_change_requests: bool,
    /// The step the comment is about, numbered as `wf task show` prints them.
    #[arg(long, value_name = "NUMBER")]
    pub step: Option<NonZeroUsize>,
    /// The comment concludes the step, so it is checked off too.
    #[arg(long, requires = "step")]
    pub done: bool,
}

#[derive(Args)]
pub struct InitArgs {
    /// The name of the workforce.
    #[arg(long, required_unless_present = "interactive")]
    pub name: Option<String>,
    /// Ask for the name, and which of the harnesses found to define agents for, with their
    /// permissions and model.
    #[arg(long, short)]
    pub interactive: bool,
    /// Your handle, the `ada` in `@ada`. Defaults to `$USER`.
    #[arg(long)]
    pub handle: Option<String>,
    /// A name for this machine, shown by `wf device list`. Defaults to its host name.
    #[arg(long)]
    pub device_name: Option<String>,
    /// Keep wf, its tasks and its agents out of what others see of the repository.
    ///
    /// The policy starts with `attribution = "principal"`, `landing = "commits"` and
    /// `task_reference = "omitted"`.
    #[arg(long)]
    pub without_trace: bool,
}

#[derive(Subcommand)]
pub enum AgentCommand {
    /// Define an agent; without `--harness`, in `$VISUAL` or `$EDITOR`.
    ///
    /// Without `--harness`, write its harness, model, what it may work on and its instructions in
    /// `$VISUAL` or `$EDITOR` at a terminal, starting from the flags given.
    Add(AgentAddArgs),
    /// List your agents and those of the other members.
    List,
    /// Show an agent: its definition, devices, sessions and activity.
    ///
    /// The devices are those that host it.
    Show {
        /// The agent: its name for one of yours, `@ada/grace` for one of another member.
        agent: String,
    },
    /// Change an agent of yours; without flags, in `$VISUAL` or `$EDITOR`.
    ///
    /// Fields that are given replace the current value. Without flags, edit it in `$VISUAL` or
    /// `$EDITOR` at a terminal.
    Edit(AgentEditArgs),
    /// Remove an agent of yours.
    ///
    /// Its sessions stay in the log; `wf agent add` brings it back.
    Remove {
        /// The agent to remove.
        name: AgentName,
    },
}

/// The name of a target branch.
fn branch_name(name: &str) -> Result<BranchName, BranchNameError> {
    BranchName::new(name)
}

/// A model as the harness is given it. An empty name is refused: every session with it fails.
pub(crate) fn model_parser(text: &str) -> Result<String, String> {
    match text.trim() {
        "" => Err("a model needs a name; without one the harness chooses".to_string()),
        model => Ok(model.to_string()),
    }
}

/// How long a session may run. Zero is refused: every session would time out as it starts.
fn max_duration_parser(text: &str) -> Result<humantime::Duration, String> {
    let duration: humantime::Duration = text.parse().map_err(|error| format!("{error}"))?;
    time_to_run(duration.into())?;
    Ok(duration)
}

/// `limit`, unless it is zero.
pub(crate) fn time_to_run(limit: Duration) -> Result<Duration, String> {
    if limit.is_zero() {
        return Err("a session needs some time to run, such as `1h`".to_string());
    }
    Ok(limit)
}

#[derive(Args)]
pub struct AgentAddArgs {
    /// The agent's name, the `grace` in `@ada/grace`. Defaults to the first name of a scientist
    /// that no agent in the workforce has.
    pub name: Option<AgentName>,
    /// The program that runs the agent: `claude-code`, `opencode`, `codex` or `gemini-cli`.
    #[arg(long)]
    pub harness: Option<HarnessName>,
    /// Define the harness although this machine cannot start it, because another member's
    /// machine can.
    #[arg(long, requires = "harness")]
    pub harness_unknown_here: bool,
    /// The model the harness runs, as `wf harness models` lists them. Defaults to the
    /// harness's own choice.
    #[arg(long, value_parser = model_parser)]
    pub model: Option<String>,
    /// What the agent can do, matched against what tasks require, such as `rust` or
    /// `review`; repeat for several.
    #[arg(long = "capability")]
    pub capabilities: Vec<Requirement>,
    /// A kind of session the dispatcher starts the agent for: `work` on tasks, `review`,
    /// `supervise` (answer blockers that mention no one) or `diagnose` (say why work failed);
    /// repeat for several. Defaults to `work`, `review` and `diagnose`.
    #[arg(long = "role")]
    pub roles: Vec<AgentRole>,
    /// What the agent is told in every brief, such as how strictly to review.
    #[arg(long)]
    pub instructions: Option<String>,
    #[command(flatten)]
    pub autonomy: AutonomyArgs,
}

// How much the agent does without the principal. Fields that are not given keep their default, or
// with `wf agent edit` their current value.
#[derive(Args)]
#[command(next_help_heading = "Autonomy")]
pub struct AutonomyArgs {
    /// `auto` lets the dispatcher start the agent on ready tasks.
    #[arg(long)]
    pub start: Option<StartMode>,
    /// `allow` (the default), `ask` or `deny` the permission requests of its sessions. A machine
    /// that runs agents without a sandbox asks instead of allowing.
    #[arg(long)]
    pub permissions: Option<PermissionMode>,
    /// How many turns in a row without a commit are answered with a nudge; the next one releases
    /// the session.
    #[arg(long)]
    pub nudges: Option<u32>,
    /// How long a session may wait for an answer, such as `2h`.
    #[arg(long, value_name = "DURATION")]
    pub park_timeout: Option<humantime::Duration>,
    /// How long only the work the agent left running in the background may hold a turn before
    /// the agent is asked about it, such as `30m` (ACP v2).
    #[arg(long, value_name = "DURATION")]
    pub background_limit: Option<humantime::Duration>,
    /// How long a session may run, such as `1h`.
    #[arg(long, value_name = "DURATION", value_parser = max_duration_parser)]
    pub max_duration: Option<humantime::Duration>,
}

impl AutonomyArgs {
    pub fn applied_to(self, mut autonomy: Autonomy) -> Autonomy {
        autonomy.start = self.start.unwrap_or(autonomy.start);
        autonomy.permissions = self.permissions.unwrap_or(autonomy.permissions);
        autonomy.nudges = self.nudges.unwrap_or(autonomy.nudges);
        autonomy.park_timeout = self.park_timeout.map_or(autonomy.park_timeout, Into::into);
        autonomy.background_limit = self
            .background_limit
            .map_or(autonomy.background_limit, Into::into);
        autonomy.max_duration = self.max_duration.map(Into::into).or(autonomy.max_duration);
        autonomy
    }
}

#[derive(Args)]
pub struct AgentEditArgs {
    /// The agent to change.
    pub name: AgentName,
    /// The program that runs the agent.
    #[arg(long)]
    pub harness: Option<HarnessName>,
    /// Define the harness although this machine cannot start it, because another member's
    /// machine can.
    #[arg(long, requires = "harness")]
    pub harness_unknown_here: bool,
    /// The model the harness runs, as `wf harness models` lists them.
    #[arg(long, value_parser = model_parser, conflicts_with = "no_model")]
    pub model: Option<String>,
    /// Go back to the harness's own choice of a model.
    #[arg(long)]
    pub no_model: bool,
    /// Replaces the capabilities; repeat for several.
    #[arg(long = "capability", conflicts_with = "no_capabilities")]
    pub capabilities: Vec<Requirement>,
    /// Remove every capability.
    #[arg(long)]
    pub no_capabilities: bool,
    /// Replaces the roles, the kinds of session the dispatcher starts the agent for: `work`,
    /// `review`, `supervise` or `diagnose`; repeat for several.
    #[arg(long = "role")]
    pub roles: Vec<AgentRole>,
    /// What the agent is told in every brief; an empty text removes them.
    #[arg(long)]
    pub instructions: Option<String>,
    #[command(flatten)]
    pub autonomy: AutonomyArgs,
    /// Let a session run for as long as it takes.
    #[arg(long, conflicts_with = "max_duration", help_heading = "Autonomy")]
    pub no_max_duration: bool,
}

impl AgentEditArgs {
    /// Whether no flag says what to change.
    pub fn changes_nothing(&self) -> bool {
        let Self {
            name: _,
            harness,
            harness_unknown_here: _,
            model,
            no_model,
            capabilities,
            no_capabilities,
            roles,
            instructions,
            autonomy:
                AutonomyArgs {
                    start,
                    permissions,
                    nudges,
                    park_timeout,
                    background_limit,
                    max_duration,
                },
            no_max_duration,
        } = self;
        harness.is_none()
            && model.is_none()
            && !no_model
            && capabilities.is_empty()
            && !no_capabilities
            && roles.is_empty()
            && instructions.is_none()
            && start.is_none()
            && permissions.is_none()
            && nudges.is_none()
            && park_timeout.is_none()
            && background_limit.is_none()
            && max_duration.is_none()
            && !no_max_duration
    }
}

#[derive(Subcommand)]
pub enum TaskCommand {
    /// Create a task; without `--title`, in `$VISUAL` or `$EDITOR`.
    ///
    /// Without `--title`, write it in `$VISUAL` or `$EDITOR` at a terminal.
    Add(TaskAddArgs),
    /// List the live tasks, filtered and grouped.
    List(TaskListArgs),
    /// Find tasks by words in their title, body and comments.
    Search(TaskSearchArgs),
    /// Show a task: its comments, links, review and what happened to it.
    Show {
        /// The start of a task id. Without one, pick at a terminal.
        task: Option<String>,
    },
    /// Change a task; without flags, in `$VISUAL` or `$EDITOR`.
    ///
    /// Without flags, edit it in `$VISUAL` or `$EDITOR` at a terminal.
    Edit(TaskEditArgs),
    /// Tick steps of a task: `wf task check k3f 1 3`.
    ///
    /// The steps are numbered as `wf task show` prints them. `wf check` runs the policy's checks
    /// instead.
    Check(TaskCheckArgs),
    /// Release drafts or reopen tasks: `wf task open k3f a8c`.
    ///
    /// Released drafts go to the dispatcher. A task a session works on is active already and stays
    /// so. To start it over, end the session first: from any machine, `wf task draft` or `wf task
    /// cancel` stops it after its current turn, then `wf task open` once it ended; `wf session
    /// stop <session>` stops it at once, but only on the session's machine, and leaves a blocker.
    Open(TaskMoveArgs),
    /// Hold tasks back as drafts, until `wf task open`.
    ///
    /// Nothing starts a draft until `wf task open`. A session working on it stops after its
    /// current turn.
    Draft(TaskMoveArgs),
    /// Put submitted work back in review, as after reopening it by mistake.
    ///
    /// Only while its latest submission stands: not merged, no work session on it, and no work
    /// since. Its review goes on where it was.
    Review(TaskMoveArgs),
    /// Finish tasks without a session.
    ///
    /// A session working on it stops after its current turn.
    Done(TaskMoveArgs),
    /// Cancel tasks.
    ///
    /// A session working on one stops after its current turn.
    Cancel(TaskMoveArgs),
    /// Add or remove a dependency.
    Link(TaskLinkArgs),
    /// Show the work of a task through git.
    ///
    /// The pager, colors and diff settings of git apply.
    Diff {
        /// The start of a task id. Without one, pick at a terminal.
        task: Option<String>,
        /// The work at a comment instead, as the device of its session had it: the start of the
        /// id of a comment by a work session, or of one that resolves a blocker a work session
        /// parked on.
        #[arg(long, value_name = "COMMENT")]
        at: Option<String>,
        /// Passed on to `git diff`, such as `--stat` or `--diff-algorithm patience -- src/`; paths follow `--`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        git_args: Vec<String>,
    },
    /// Check out the work of a task in the main checkout; `-` goes back.
    ///
    /// The work is checked out detached.
    Checkout {
        /// The task, or `-` for where the checkout was before.
        task: Option<String>,
    },
    /// Print the directory of the agent repository of a task, as in `cd $(wf task path k3f7)`.
    Path {
        /// The start of a task id. Without one, pick at a terminal.
        task: Option<String>,
    },
    /// Hide a task from lists; its history stays.
    ///
    /// `--done` and `--cancelled` archive every live task that is done or cancelled.
    Archive {
        /// The start of a task id. Without one, pick at a terminal.
        #[arg(conflicts_with_all = ["done", "cancelled"])]
        task: Option<String>,
        /// Archive every live task that is done.
        #[arg(long)]
        done: bool,
        /// Archive every live task that is cancelled.
        #[arg(long)]
        cancelled: bool,
    },
    /// Bring an archived task back.
    Unarchive {
        /// The start of a task id. Without one, pick at a terminal.
        task: Option<String>,
    },
}

#[derive(Args)]
pub struct TaskMoveArgs {
    /// The starts of task ids. Without any, pick one at a terminal.
    pub tasks: Vec<String>,
    /// Why, kept with each move.
    #[arg(long)]
    pub note: Option<String>,
}

/// The states, as `--state` takes them: the values complete and show in `--help`.
fn task_state_parser() -> impl TypedValueParser<Value = ShownState> {
    PossibleValuesParser::new(ShownState::ALL.map(ShownState::name))
        .map(|name| name.parse().expect("every possible value is a state"))
}

/// Without `--title`, opens a new task as markdown with TOML front matter in `$VISUAL` or
/// `$EDITOR` when run at a terminal.
#[derive(Args)]
pub struct TaskAddArgs {
    /// What the task is about, in one line.
    #[arg(short, long)]
    pub title: Option<String>,
    /// The description, in markdown; `- [ ]` lines are steps.
    #[arg(long, allow_hyphen_values = true)]
    pub body: Option<String>,
    /// `P0` (most urgent) to `P3`.
    #[arg(long)]
    pub priority: Option<Priority>,
    /// A label; repeat for several.
    #[arg(long = "label")]
    pub labels: Vec<Label>,
    /// What an agent or machine needs to take it, such as `rust` or `gpu`; repeat for several.
    #[arg(long = "requires")]
    pub requires: Vec<Requirement>,
    /// The review level the work needs, a name from the policy's `[[review]]` list.
    #[arg(long)]
    pub review: Option<ReviewLevelName>,
    /// What happens when a session on it ends without finishing, a name from the policy's
    /// `[[recovery]]` list.
    #[arg(long)]
    pub recovery: Option<RecoveryLevelName>,
    /// Release it at once: an agent can start on it. Without this it is a draft until `wf task
    /// open`.
    #[arg(long)]
    pub open: bool,
    /// Create it as a draft, which is the default: nothing starts it until `wf task open`.
    #[arg(long, conflicts_with = "open")]
    pub draft: bool,
    /// The bundle to put it in: the start of its id.
    #[arg(long)]
    pub bundle: Option<String>,
    /// The branch its work starts from and is merged into, if not that of its bundle or the
    /// policy's `[merge] target`. A branch that only your checkout has is pushed to `wf`.
    #[arg(long, value_name = "BRANCH", value_parser = branch_name)]
    pub target: Option<BranchName>,
    /// A task that has to be done before this one can start: the start of its id; repeat for
    /// several.
    #[arg(long = "depends-on", value_name = "TASK")]
    pub depends_on: Vec<String>,
    /// Open the task in the editor before creating it, filled in with the flags given.
    #[arg(long)]
    pub edit: bool,
}

/// The filters `wf task list` and `wf task search` narrow the tasks with.
#[derive(Args)]
pub struct TaskFilterArgs {
    /// Only tasks in these states, such as `draft,open`. Work in `review` waits for a verdict;
    /// work that is `merging` is approved, or needs no review.
    #[arg(long, value_delimiter = ',', value_parser = task_state_parser())]
    pub state: Vec<ShownState>,
    /// Only tasks with this label.
    #[arg(long)]
    pub label: Option<Label>,
    /// Only tasks of this priority.
    #[arg(long)]
    pub priority: Option<Priority>,
    /// Include archived tasks.
    #[arg(long)]
    pub archived: bool,
    /// Only open tasks whose dependencies are all done and whose requirements some agent meets, so
    /// they can be worked on now.
    #[arg(short, long)]
    pub ready: bool,
    /// Only the tasks this agent of yours would be given on this machine.
    #[arg(long = "for", value_name = "AGENT", requires = "ready")]
    pub for_agent: Option<AgentName>,
    /// Only open tasks waiting on dependencies that are not done yet.
    #[arg(long)]
    pub blocked: bool,
    /// Only open tasks with a cancelled dependency; someone has to act to free them.
    #[arg(long)]
    pub stranded: bool,
    /// Only open tasks that would be ready, but require what no agent offers.
    #[arg(long)]
    pub unstaffed: bool,
    /// Only open tasks that a hold on the workforce or their bundle keeps sessions from
    /// starting on.
    #[arg(long)]
    pub held: bool,
    /// Only the tasks in this bundle: the start of its id.
    #[arg(long)]
    pub bundle: Option<String>,
}

#[derive(Args)]
pub struct TaskListArgs {
    #[command(flatten)]
    pub filters: TaskFilterArgs,
    /// Show the tasks in groups.
    #[arg(long, value_enum)]
    pub group_by: Option<TaskGrouping>,
    /// The order of the tasks, within each group.
    #[arg(long, value_enum, default_value_t = TaskOrder::Priority)]
    pub sort: TaskOrder,
}

#[derive(Args)]
pub struct TaskSearchArgs {
    /// The words to find, in any order and case. A task must have all of them in its title, body
    /// and comments together; a task id or its start (`#7ph6ds`) finds that task.
    #[arg(required = true)]
    pub query: Vec<String>,
    #[command(flatten)]
    pub filters: TaskFilterArgs,
}

/// What `wf task list --sort` orders by. Archived tasks come after the live ones, by when they
/// were archived.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum TaskOrder {
    /// By priority, `P0` first and tasks without one last, then by creation.
    #[default]
    Priority,
    /// By creation, the oldest first.
    Created,
    /// In the order their work went into the target, by the latest merge; tasks not merged
    /// after them, by priority.
    Merged,
    /// By state, in the order `draft`, `open`, `active`, `review`, `merging`, `done`, `cancelled`,
    /// then by priority.
    State,
}

/// What `wf task list --group-by` groups by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TaskGrouping {
    /// By state, in the order `draft`, `open`, `active`, `review`, `merging`, `done`, `cancelled`.
    State,
    /// Open tasks by `ready`, `claimed`, `blocked`, `held`, `unstaffed` and `stranded`; the
    /// rest as `not_open`.
    Readiness,
    /// By label, alphabetically; a task with several labels appears under each, and tasks
    /// without one under `unlabeled`.
    Label,
    /// By priority, `P0` first; tasks without one under `no_priority`.
    Priority,
    /// By bundle, most urgent first; tasks without one under `no_bundle`.
    Bundle,
}

impl TaskFilterArgs {
    /// Whether a task passes the `--ready`, `--blocked`, `--held`, `--unstaffed` and
    /// `--stranded` filters; given together they match any of them.
    pub fn accepts(&self, readiness: Option<Readiness>) -> bool {
        if !(self.ready || self.blocked || self.held || self.unstaffed || self.stranded) {
            return true;
        }
        match readiness {
            Some(Readiness::Ready) => self.ready,
            Some(Readiness::Claimed) => false,
            Some(Readiness::Blocked) => self.blocked,
            Some(Readiness::Held(_)) => self.held,
            Some(Readiness::Unstaffed) => self.unstaffed,
            Some(Readiness::Stranded) => self.stranded,
            None => false,
        }
    }
}

/// Without a task, picks one at a terminal. Without any flag, opens the task as markdown with TOML front matter in `$VISUAL` or `$EDITOR`
/// when run at a terminal.
#[derive(Args)]
pub struct TaskEditArgs {
    /// The start of a task id. Without one, pick at a terminal.
    pub task: Option<String>,
    /// Open the task in the editor after applying the flags given.
    #[arg(long)]
    pub edit: bool,
    /// Replaces the title.
    #[arg(short, long)]
    pub title: Option<String>,
    /// Replaces the description.
    #[arg(long, allow_hyphen_values = true)]
    pub body: Option<String>,
    /// `P0` (most urgent) to `P3`.
    #[arg(long)]
    pub priority: Option<Priority>,
    /// Add a label; repeat for several.
    #[arg(long = "add-label")]
    pub add_labels: Vec<Label>,
    /// Remove a label; repeat for several.
    #[arg(long = "remove-label")]
    pub remove_labels: Vec<Label>,
    /// Add a requirement; repeat for several.
    #[arg(long = "add-requires")]
    pub add_requires: Vec<Requirement>,
    /// Remove a requirement; repeat for several.
    #[arg(long = "remove-requires")]
    pub remove_requires: Vec<Requirement>,
    /// The review level the work needs, a name from the policy's `[[review]]` list, or `default`
    /// for the level of the policy's `[tasks]`.
    #[arg(long)]
    pub review: Option<LevelChoice<ReviewLevelName>>,
    /// What happens when a session on it ends without finishing, a name from the policy's
    /// `[[recovery]]` list, or `default` for the level of the policy's `[tasks]`.
    #[arg(long)]
    pub recovery: Option<LevelChoice<RecoveryLevelName>>,
    /// Put it in this bundle, the start of its id, out of the one it is in.
    #[arg(long, conflicts_with = "no_bundle")]
    pub bundle: Option<String>,
    /// Take it out of its bundle.
    #[arg(long)]
    pub no_bundle: bool,
    /// The branch its work starts from and is merged into. A branch that only your checkout has
    /// is pushed to `wf`. It stays once work on the task has begun.
    #[arg(long, value_name = "BRANCH", value_parser = branch_name, conflicts_with = "no_target")]
    pub target: Option<BranchName>,
    /// Name no target of its own: its work goes into that of its bundle, else the policy's.
    #[arg(long)]
    pub no_target: bool,
}

#[derive(Subcommand)]
pub enum BundleCommand {
    /// Create a bundle; without `--title`, in `$VISUAL` or `$EDITOR`.
    ///
    /// Put tasks in it with `wf task add --bundle` or `wf task edit --bundle`.
    Add(BundleAddArgs),
    /// List the live bundles with their progress, most urgent first.
    List {
        /// Include archived bundles.
        #[arg(long)]
        archived: bool,
    },
    /// Show a bundle: its tasks, comments and what happened to it.
    Show {
        /// The start of a bundle id. Without one, pick at a terminal.
        bundle: Option<String>,
    },
    /// Change a bundle; without flags, in `$VISUAL` or `$EDITOR`.
    Edit(BundleEditArgs),
    /// Run a bundle: its open tasks go as their own state and readiness say.
    Open(BundleMoveArgs),
    /// Hold a bundle back while it is planned: nothing starts its tasks until `wf bundle open`.
    Draft(BundleMoveArgs),
    /// Finish a bundle. Its tasks stay where they are; nothing starts the open ones.
    Done(BundleMoveArgs),
    /// Drop a bundle. Its tasks stay where they are; nothing starts the open ones.
    Cancel(BundleMoveArgs),
    /// Hide a done or cancelled bundle from lists; its tasks stay.
    Archive {
        /// The start of a bundle id. Without one, pick at a terminal.
        bundle: Option<String>,
    },
    /// Bring an archived bundle back.
    Unarchive {
        /// The start of a bundle id. Without one, pick at a terminal.
        bundle: Option<String>,
    },
}

/// Without `--title`, opens a new bundle as markdown with TOML front matter in `$VISUAL` or
/// `$EDITOR` when run at a terminal.
#[derive(Args)]
pub struct BundleAddArgs {
    /// What the bundle is about, in one line.
    #[arg(short, long)]
    pub title: Option<String>,
    /// The goal, and the plan while it is drafted, in markdown.
    #[arg(long, allow_hyphen_values = true)]
    pub body: Option<String>,
    /// `P0` (most urgent) to `P3`: its tasks go before those of less urgent bundles.
    #[arg(long)]
    pub priority: Option<Priority>,
    /// The branch the work on its tasks starts from and is merged into, but for a task that names
    /// its own, if not the policy's `[merge] target`. A branch that only your checkout has is
    /// pushed to `wf`.
    #[arg(long, value_name = "BRANCH", value_parser = branch_name)]
    pub target: Option<BranchName>,
    /// Create it as a draft: nothing starts its tasks until `wf bundle open`.
    #[arg(long)]
    pub draft: bool,
    /// Open the bundle in the editor before creating it, filled in with the flags given.
    #[arg(long)]
    pub edit: bool,
}

/// Without any flag, opens the bundle as markdown with TOML front matter in `$VISUAL` or
/// `$EDITOR` when run at a terminal.
#[derive(Args)]
pub struct BundleEditArgs {
    /// The start of a bundle id. Without one, pick at a terminal.
    pub bundle: Option<String>,
    /// Open the bundle in the editor after applying the flags given.
    #[arg(long)]
    pub edit: bool,
    /// Replaces the title.
    #[arg(short, long)]
    pub title: Option<String>,
    /// Replaces the body.
    #[arg(long, allow_hyphen_values = true)]
    pub body: Option<String>,
    /// `P0` (most urgent) to `P3`.
    #[arg(long)]
    pub priority: Option<Priority>,
    /// The branch the work on its tasks starts from and is merged into, but for a task that names
    /// its own. A branch that only your checkout has is pushed to `wf`. It stays once work on one
    /// of those tasks has begun.
    #[arg(long, value_name = "BRANCH", value_parser = branch_name, conflicts_with = "no_target")]
    pub target: Option<BranchName>,
    /// Name no target: the work on its tasks goes into the policy's, but for a task that names
    /// its own.
    #[arg(long)]
    pub no_target: bool,
}

#[derive(Args)]
pub struct BundleMoveArgs {
    /// The start of a bundle id. Without one, pick at a terminal.
    pub bundle: Option<String>,
    /// Why, kept with the move.
    #[arg(long)]
    pub note: Option<String>,
}

/// What `wf task edit --review` and `--recovery` set.
#[derive(Clone, Debug)]
pub enum LevelChoice<Name> {
    /// The task follows the level of the policy's `[tasks]`.
    Default,
    Level(Name),
}

impl<Name: std::str::FromStr> std::str::FromStr for LevelChoice<Name> {
    type Err = Name::Err;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "default" => Ok(LevelChoice::Default),
            level => level.parse().map(LevelChoice::Level),
        }
    }
}

impl<Name> LevelChoice<Name> {
    /// The level the task names itself: none when it follows the policy's `[tasks]`.
    pub fn into_level(self) -> Option<Name> {
        match self {
            LevelChoice::Default => None,
            LevelChoice::Level(name) => Some(name),
        }
    }
}

impl TaskEditArgs {
    pub fn has_changes(&self) -> bool {
        self.title.is_some()
            || self.body.is_some()
            || self.priority.is_some()
            || self.review.is_some()
            || self.recovery.is_some()
            || !self.add_labels.is_empty()
            || !self.remove_labels.is_empty()
            || !self.add_requires.is_empty()
            || !self.remove_requires.is_empty()
            || self.bundle.is_some()
            || self.no_bundle
            || self.target.is_some()
            || self.no_target
    }
}

#[derive(Args)]
pub struct TaskCheckArgs {
    /// The start of a task id.
    pub task: String,
    /// The numbers of the steps.
    #[arg(required = true)]
    pub numbers: Vec<NonZeroUsize>,
    /// Unticks the steps instead.
    #[arg(long)]
    pub remove: bool,
}

#[derive(Args)]
#[command(group(ArgGroup::new("link").args(["depends_on", "remove_depends_on"])))]
pub struct TaskLinkArgs {
    /// The start of a task id. Without one, pick at a terminal.
    pub task: Option<String>,
    /// The task cannot start before this one is done.
    #[arg(long)]
    pub depends_on: Option<String>,
    /// Remove a dependency.
    #[arg(long)]
    pub remove_depends_on: Option<String>,
}

#[derive(Subcommand)]
pub enum PolicyCommand {
    /// Print the policy in effect.
    Show,
    /// Edit the policy in `$VISUAL` or `$EDITOR`, then apply it.
    Edit,
    /// Replace the policy with a file. Needs the principal key of an owner.
    Apply {
        /// A TOML file with the whole policy.
        file: PathBuf,
    },
    /// Print a preset policy to start from.
    ///
    /// Apply it with `wf policy preset automated > policy.toml`, then `wf policy apply
    /// policy.toml`. Its comments say what else the preset needs.
    Preset {
        /// Which preset.
        preset: PolicyPreset,
    },
}

/// A policy `wf policy preset` prints. The sandbox is not part of the policy: each preset says in
/// its comments what to set in the machine config.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PolicyPreset {
    /// Nothing is reviewed, and agents run without nono, on a machine that is a sandbox itself.
    Barebones,
    /// You review every task, and agents run in a sandbox: the policy `wf init` starts with.
    Simple,
    /// An agent reviews every task, and agents run in a sandbox.
    Automated,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_is_in_exactly_one_help_group() {
        let command = Cli::command();
        let grouped: Vec<&str> = COMMAND_GROUPS
            .iter()
            .flat_map(|names| names.iter().copied())
            .collect();
        let mut missing: Vec<_> = command
            .get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set())
            .map(|subcommand| subcommand.get_name())
            .filter(|name| *name != "help" && !grouped.contains(name))
            .collect();
        missing.sort();
        assert!(missing.is_empty(), "not in a help group: {missing:?}");
        for name in &grouped {
            assert!(
                command.find_subcommand(name).is_some(),
                "no command `{name}`"
            );
            assert_eq!(
                grouped.iter().filter(|other| *other == name).count(),
                1,
                "`{name}` twice"
            );
        }
    }

    #[test]
    fn the_counting_of_commands_knows_which_have_subcommands() {
        let command = Cli::command();
        let mut groups: Vec<&str> = command
            .get_subcommands()
            .filter(|subcommand| subcommand.has_subcommands())
            .map(|subcommand| subcommand.get_name())
            .collect();
        groups.sort_unstable();
        assert_eq!(groups, wf_harness::usage::WF_COMMAND_GROUPS);
    }

    #[test]
    fn the_comment_of_a_diff_is_wfs_before_or_after_the_task_and_git_args_follow() {
        for args in [
            ["wf", "task", "diff", "--at", "c7", "k3f", "--stat"],
            ["wf", "task", "diff", "k3f", "--at", "c7", "--stat"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let Some(Command::Task(TaskCommand::Diff { task, at, git_args })) = cli.command else {
                panic!("wf task diff");
            };
            assert_eq!(
                (task.as_deref(), at.as_deref(), git_args),
                (Some("k3f"), Some("c7"), vec!["--stat".to_string()]),
                "{args:?}"
            );
        }
    }
}

#[cfg(test)]
mod help_tests {
    use super::HELP_WIDTH;
    use crate::text::display_width;

    /// Every command, argument and flag says what it is for.
    #[test]
    fn everything_has_help() {
        fn walk(command: &clap::Command, path: &str, missing: &mut Vec<String>) {
            for argument in command.get_arguments() {
                let builtin = matches!(argument.get_id().as_str(), "help" | "version");
                if !builtin && argument.get_help().is_none() && !argument.is_hide_set() {
                    missing.push(format!("{path} {}", argument.get_id()));
                }
            }
            for sub in command.get_subcommands() {
                let sub_path = format!("{path} {}", sub.get_name());
                if sub.get_about().is_none() && sub.get_name() != "help" {
                    missing.push(sub_path.clone());
                }
                walk(sub, &sub_path, missing);
            }
        }
        let mut missing = Vec::new();
        walk(&super::command(), "wf", &mut missing);
        assert!(missing.is_empty(), "no help for:\n{}", missing.join("\n"));
    }

    /// `-h` and `--help` of every command fit in the columns help may take.
    #[test]
    fn no_line_of_help_is_too_wide() {
        fn walk(command: &mut clap::Command, path: &str, too_wide: &mut Vec<String>) {
            // Printing a `StyledStr` leaves out the styling.
            let helps = [
                ("-h", command.render_help().to_string()),
                ("--help", command.render_long_help().to_string()),
            ];
            for (flag, help) in helps {
                for line in help.lines() {
                    let width = display_width(line);
                    if width > HELP_WIDTH {
                        too_wide.push(format!("{path} {flag}, {width} columns: {line}"));
                    }
                }
            }
            for sub in command.get_subcommands_mut() {
                let sub_path = format!("{path} {}", sub.get_name());
                walk(sub, &sub_path, too_wide);
            }
        }
        // A set width keeps clap from asking the terminal or `COLUMNS`; building the command
        // hands it down to the subcommands.
        let mut command = super::command().term_width(HELP_WIDTH);
        command.build();
        let mut too_wide = Vec::new();
        walk(&mut command, "wf", &mut too_wide);
        assert!(
            too_wide.is_empty(),
            "wider than {HELP_WIDTH} columns:\n{}",
            too_wide.join("\n")
        );
    }
}
