//! Finding the workforce for the current directory and opening it.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use serde::{Deserialize, Serialize};
use wf_core::event::{Event, EventBody};
use wf_core::id::{BundleId, CommentId, EventId, HashId, ItemId, SessionId, TaskId, WorkforceId};
use wf_core::identity::{Actor, AgentId, DeviceKey, DeviceSigner, PrincipalKey, PrincipalSigner};
use wf_core::inbox::Unread;
use wf_core::lifecycle::{AfterStop, Finish};
use wf_core::policy::{BranchName, MergeMode};
use wf_core::remedy::Remedy;
use wf_core::session::CommitId;
use wf_core::state::State;
use wf_core::target::TargetUse;
use wf_daemon::caches::CacheUsage;
use wf_daemon::caller::Caller;
use wf_daemon::client::{ClientError, DaemonClient};
use wf_daemon::data_dir::DataDirError;
use wf_daemon::proto::{
    ChangesDiff, EndAnswer, HeldPermission, LiveDiff, ProtoError, SnapshotDiff, TranscriptCopy,
};
use wf_daemon::{DaemonError, Failure, MachineFaults, MergeProgress, RemovalNotice};
use wf_harness::Permission;
use wf_store::{EventStore, RedbStore, Replica};

use wf_daemon::DataDir;
use wf_daemon::caller::{SESSION_VARIABLE, WORKFORCE_VARIABLE};

use crate::report::{WorkforceUnreadable, advised};
use crate::view::{CheckoutMove, CheckoutTarget, TargetFollowed, TargetNamedBy};

pub const WORKFORCE_FILE: &str = ".workforce.toml";

/// The repository only holds the workforce id. It identifies, and is not a capability.
#[derive(Serialize, Deserialize)]
pub struct WorkforceFile {
    pub id: WorkforceId,
}

fn agent_actor(state: &State, session: &str) -> anyhow::Result<Actor> {
    let id: SessionId = session
        .parse()
        .with_context(|| format!("{SESSION_VARIABLE} is not a session id"))?;
    session_actor(state, id)
}

fn session_actor(state: &State, id: SessionId) -> anyhow::Result<Actor> {
    let folded = state
        .session(id)
        .ok_or_else(|| anyhow!("session {} is not one of this workforce", id.short()))?;
    Ok(folded.actor())
}

/// Looks for `.workforce.toml` in `start` and its parents. Inside a session the workforce is the
/// session's, whatever the file says. `None` when there is no such file; one that cannot be read
/// is an error, so that nobody takes it for a missing one and overwrites it.
pub fn find_workforce(start: &Path) -> anyhow::Result<Option<(PathBuf, WorkforceId)>> {
    for directory in start.ancestors() {
        let path = directory.join(WORKFORCE_FILE);
        if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            let file: WorkforceFile = toml::from_str(&text)
                .with_context(|| format!("{} is not a valid workforce file", path.display()))?;
            let id = match std::env::var(WORKFORCE_VARIABLE) {
                Ok(id) => id
                    .parse()
                    .with_context(|| format!("{WORKFORCE_VARIABLE} is not a workforce id"))?,
                Err(_) => file.id,
            };
            return Ok(Some((path, id)));
        }
    }
    Ok(None)
}

/// [`find_workforce`], for what only works in the directory of a workforce.
pub fn require_workforce(start: &Path) -> anyhow::Result<(PathBuf, WorkforceId)> {
    find_workforce(start)?.ok_or_else(|| {
        advised(
            format!("no {WORKFORCE_FILE} found here or in a parent directory"),
            Remedy::run("make this repository a workforce first", "wf init"),
        )
    })
}

/// `file`, which is in `start` or a parent of it, as a path from `start`.
fn seen_from(start: &Path, file: &Path) -> String {
    let above = file
        .parent()
        .and_then(|directory| start.strip_prefix(directory).ok())
        .map(|below| below.components().count());
    match (above, file.file_name()) {
        (Some(above), Some(name)) => format!("{}{}", "../".repeat(above), name.display()),
        (None, _) | (_, None) => file.display().to_string(),
    }
}

pub fn store_path(data: &DataDir, id: &WorkforceId) -> anyhow::Result<PathBuf> {
    let directory = data.workforce(id);
    std::fs::create_dir_all(&directory)?;
    Ok(data.store(id))
}

/// Where a command reads and writes the workforce: a running daemon, which owns the store, or
/// the store itself, opened by this process.
enum Source {
    /// The store, and the device key this process signs with.
    Local(Replica<RedbStore>, Box<DeviceSigner>),
    Daemon {
        client: RefCell<DaemonClient>,
        state: Box<State>,
    },
}

pub struct Workspace {
    source: Source,
    pub data: DataDir,
    workforce: WorkforceId,
    device: DeviceKey,
    /// The member this machine belongs to; `actor` is the principal or a session of theirs.
    principal: PrincipalKey,
    actor: Actor,
    /// The directory of the workforce file, if there is one: the principal's checkout, or in a
    /// session the agent's repository.
    checkout: Option<PathBuf>,
}

/// The two repositories whose target branches follow each other.
struct TargetRepositories<'a> {
    checkout: &'a Path,
    /// wf's own.
    bare: PathBuf,
    /// Where the checkout's commits on a target go.
    upstream: wf_vcs::Upstream,
    policy_target: &'a BranchName,
}

impl TargetRepositories<'_> {
    fn tips(&self, target: &BranchName) -> wf_vcs::TargetTips {
        wf_vcs::target_tips(self.checkout, &self.bare, target.as_str())
    }
}

/// A target branch the checkout and wf's repository keep in step.
struct FollowedTarget<'a> {
    branch: &'a BranchName,
    named_by: TargetNamedBy,
    usage: TargetUse,
}

/// Which side [`Workspace::follow_targets`] may move to bring the targets of the principal's
/// checkout and wf's in step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Movable {
    /// The checkout's, to the work merged in wf's repository: every command does that.
    Checkout,
    /// Either: wf's also takes the commits of the checkout, so that agents start from them. The
    /// commands that lead to agents starting do that.
    Both,
}

/// Why [`Workspace::reconnect`] did not connect.
#[derive(Debug)]
pub enum Reconnect {
    /// No daemon listens, as while one restarts.
    NoDaemon,
    /// The daemon speaks another protocol than this build.
    Refused {
        daemon: u32,
        client: u32,
    },
    Failed(anyhow::Error),
}

/// Whether `error` is the connection to the daemon breaking, as when the daemon stops, rather
/// than the daemon refusing a call.
pub fn connection_broke(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Proto(ProtoError::Io(_) | ProtoError::Frame(_)))
    )
}

/// The replica of a command that talks to the network itself, or the daemon that does.
pub enum Replicated {
    Local(Box<Replica<RedbStore>>, Box<DeviceSigner>),
    Daemon(Box<DaemonClient>),
}

impl Workspace {
    /// Uses the daemon when one is running, and opens the store otherwise.
    pub fn open(data: DataDir, start: &Path, refold: bool) -> anyhow::Result<Self> {
        if refold {
            data.require_no_daemon("refolding the log")?;
        }
        // A session may run in an empty directory, without a workforce file to find, or resolve a
        // merge conflict in it; its workforce is known without the file.
        let (file, id) = match std::env::var(WORKFORCE_VARIABLE) {
            Ok(id) => (
                find_workforce(start).ok().flatten().map(|(file, _)| file),
                id.parse()
                    .with_context(|| format!("{WORKFORCE_VARIABLE} is not a workforce id"))?,
            ),
            Err(_) => {
                let (file, id) = require_workforce(start)?;
                (Some(file), id)
            }
        };
        let unreadable = |failure| WorkforceUnreadable {
            workforce: id,
            named_by: file.as_deref().map_or_else(
                || WORKFORCE_VARIABLE.to_string(),
                |file| seen_from(start, file),
            ),
            failure,
        };
        let checkout = file
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        // With a daemon, only the daemon reads the device key: agents are not let to.
        if !refold && let Some(mut client) = data.connect_daemon()? {
            let device = client.device();
            let state = client.state(id).map_err(|error| match error {
                ClientError::Failed(failure) => unreadable(failure).into(),
                error @ (ClientError::Proto(_) | ClientError::Unrecognized) => {
                    anyhow::Error::from(error)
                }
            })?;
            return Self::bound(
                Source::Daemon {
                    client: RefCell::new(client),
                    state: Box::new(state),
                },
                data,
                id,
                device,
                checkout,
            );
        }
        let signer = data
            .device()?
            .ok_or_else(|| anyhow!("no device key; this machine has not joined the workforce"))?;
        let store = store_path(&data, &id)?;
        let opened = if refold {
            Replica::refold_at(&store, id)
        } else {
            Replica::open_at(&store, id)
        };
        let replica = opened.map_err(|error| unreadable(Failure::of(&error)))?;
        if replica.state().workforce_id() != Some(id) {
            return Err(unreadable(Failure::of(&DaemonError::UnknownWorkforce(id))).into());
        }
        let device = signer.key();
        Self::bound(
            Source::Local(replica, Box::new(signer)),
            data,
            id,
            device,
            checkout,
        )
    }

    fn bound(
        source: Source,
        data: DataDir,
        workforce: WorkforceId,
        device: DeviceKey,
        checkout: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let state = match &source {
            Source::Local(replica, _) => replica.state(),
            Source::Daemon { state, .. } => state,
        };
        let principal = state.principal_of(&device).ok_or_else(|| {
            anyhow!("this machine's device key is not bound to a member of the workforce")
        })?;
        let actor = match &source {
            Source::Daemon { client, .. } => match client.borrow().caller() {
                Caller::Principal => Actor::Principal(principal),
                Caller::Session { session, .. } => session_actor(state, session)?,
            },
            Source::Local(..) => match std::env::var(SESSION_VARIABLE) {
                Ok(session) => agent_actor(state, &session)?,
                Err(_) => Actor::Principal(principal),
            },
        };
        Ok(Self {
            source,
            data,
            workforce,
            device,
            principal,
            actor,
            checkout,
        })
    }

    /// Hands over the replica, for commands that share it with the network.
    pub fn into_replicated(self) -> (Replicated, WorkforceId) {
        let replicated = match self.source {
            Source::Local(replica, signer) => Replicated::Local(Box::new(replica), signer),
            Source::Daemon { client, .. } => Replicated::Daemon(Box::new(client.into_inner())),
        };
        (replicated, self.workforce)
    }

    /// Who the events this process writes are by: the principal, or the session it works in.
    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// The session this process works in: the daemon's say, or `WF_SESSION` without a daemon.
    pub fn session(&self) -> Option<SessionId> {
        match &self.actor {
            Actor::Agent { session, .. } => Some(*session),
            Actor::Principal(_) | Actor::Daemon(_) => None,
        }
    }

    pub fn device_key(&self) -> DeviceKey {
        self.device
    }

    /// Who removed this machine from the workforce, as far as it knows: from the log, or from the
    /// device that refused it.
    pub fn removed_by(&self) -> Option<PrincipalKey> {
        RemovalNotice::at(self.data.removal_notice(&self.workforce))
            .removed_by(self.state(), self.device)
    }

    /// The member this machine belongs to, checked when the workspace was opened.
    pub fn principal(&self) -> PrincipalKey {
        self.principal
    }

    /// The bare repository of the workforce on this machine, `<wf>/git`: the target and the
    /// branches of the items, which is where the daemon merges and the work is read from.
    pub fn repository(&self) -> anyhow::Result<wf_vcs::GitCli> {
        let path = wf_vcs::bare_repository(&self.data.workforce(&self.workforce));
        Ok(wf_vcs::GitCli::open(&path)?)
    }

    /// The checkout the workforce file is in: the principal's own repository, which has the
    /// bare repository as its remote `wf`.
    pub fn checkout(&self) -> anyhow::Result<wf_vcs::GitCli> {
        let directory = self
            .checkout
            .as_deref()
            .ok_or_else(|| anyhow!("no {WORKFORCE_FILE} found here or in a parent directory"))?;
        Ok(wf_vcs::GitCli::open(directory)?)
    }

    /// How the target branches of the principal's checkout differ from those of wf's repository,
    /// which agents start from, those that do: the policy's first. Nothing inside a session, whose
    /// checkout is the agent's, outside a checkout, before wf's repository is there, or when git
    /// cannot tell: the comparison only informs, and never keeps a command from running.
    pub fn checkout_targets(&self) -> Vec<CheckoutTarget> {
        let Some(repositories) = self.target_repositories() else {
            return Vec::new();
        };
        self.followed_targets()
            .into_iter()
            .filter_map(|target| {
                let standing = self.target_standing(&repositories, &target)?;
                self.checkout_target(&repositories, &target, standing)
            })
            .collect()
    }

    /// Brings each target branch of the principal's checkout and wf's in step where one
    /// fast-forwards the other and `movable` lets that side move, and says what moved or how they
    /// still stand apart. It does not matter which branch is checked out. In merge mode `origin`
    /// nothing pushes to wf's repository, which follows the origin. A branch that is no target is
    /// never looked at, and one no work goes into any more only takes what was merged. Nothing
    /// where [`Workspace::checkout_targets`] has nothing to say. A move that fails, as on
    /// uncommitted changes the fast-forward would touch, leaves both as they were.
    pub fn follow_targets(&self, movable: Movable) -> Vec<TargetFollowed> {
        let Some(repositories) = self.target_repositories() else {
            return Vec::new();
        };
        self.followed_targets()
            .into_iter()
            .filter_map(|target| self.follow_target(&repositories, &target, movable))
            .collect()
    }

    /// [`Workspace::follow_targets`] for one of them.
    fn follow_target(
        &self,
        repositories: &TargetRepositories<'_>,
        target: &FollowedTarget<'_>,
        movable: Movable,
    ) -> Option<TargetFollowed> {
        use wf_vcs::{TargetStanding, Upstream};
        let standing = self.target_standing(repositories, target)?;
        let TargetRepositories {
            checkout,
            bare,
            upstream,
            ..
        } = repositories;
        let branch = target.branch.as_str();
        let pushes = match (movable, upstream, target.usage) {
            (Movable::Both, Upstream::Wf, TargetUse::InUse) => true,
            (Movable::Checkout, _, _)
            | (Movable::Both, Upstream::Origin, _)
            | (Movable::Both, Upstream::Wf, TargetUse::Left) => false,
        };
        let push = |moved: CheckoutMove| {
            self.fetch_policy_target_only(repositories);
            wf_vcs::push_target(checkout, bare, branch).ok()?;
            self.tell_target_pushed();
            Some(moved)
        };
        let moved = match standing {
            TargetStanding::Behind { commits } => {
                self.fetch_policy_target_only(repositories);
                wf_vcs::fast_forward_target(checkout, bare, branch)
                    .ok()
                    .map(|()| CheckoutMove::fast_forwarded(branch, commits))
            }
            TargetStanding::OnlyInCheckout if pushes => push(CheckoutMove::created(branch)),
            TargetStanding::Ahead { commits } if pushes => {
                push(CheckoutMove::pushed(branch, commits))
            }
            TargetStanding::OnlyInCheckout
            | TargetStanding::Ahead { .. }
            | TargetStanding::Same
            | TargetStanding::Diverged { .. } => None,
        };
        match moved {
            Some(moved) => Some(TargetFollowed::Moved(moved)),
            None => self
                .checkout_target(repositories, target, standing)
                .map(TargetFollowed::Apart),
        }
    }

    /// Makes sure that the branch `body` gives work to is there for agents to start from, before
    /// `body` is written: pushes it to wf's repository where only the principal's checkout has it,
    /// or has more of it, and says so. One that is nowhere is refused. Nothing for the policy's
    /// target, which [`Workspace::follow_targets`] follows, and for an event that is refused
    /// anyway, whose author says why.
    pub fn bring_target_of(&self, body: &EventBody) -> anyhow::Result<Option<TargetFollowed>> {
        let state = self.state();
        let Some(branch) = state.target_given_by(body) else {
            return Ok(None);
        };
        let allowed = state
            .check_actor(self.device, &self.actor, body)
            .and_then(|()| state.check_policy(body));
        if allowed.is_err() {
            return Ok(None);
        }
        let repositories = self.target_repositories();
        // Work is about to go into it.
        let target = FollowedTarget {
            branch: &branch,
            named_by: TargetNamedBy::Items,
            usage: TargetUse::InUse,
        };
        let followed = repositories
            .as_ref()
            .and_then(|repositories| self.follow_target(repositories, &target, Movable::Both));
        self.require_target(&branch, repositories.as_ref())?;
        // How a target that work goes into already stands was said as the command started.
        Ok(followed.filter(|followed| match followed {
            TargetFollowed::Moved(_) => true,
            TargetFollowed::Apart(_) => !state.targets_in_use().contains(&branch),
        }))
    }

    /// Refuses `target` when it is neither in the log, nor in wf's repository, nor in merge mode
    /// `origin` at the origin, and says how to create it. An origin that cannot be asked is no
    /// reason to refuse: once it can be, the daemon tells if the branch is missing.
    fn require_target(
        &self,
        target: &BranchName,
        repositories: Option<&TargetRepositories<'_>>,
    ) -> anyhow::Result<()> {
        if self.state().target_commit(target).is_some() {
            return Ok(());
        }
        let git = self.repository()?;
        match git.branch_head(target.as_str()) {
            Ok(_) => return Ok(()),
            Err(wf_vcs::VcsError::NoBranch(_)) => {}
            Err(error) => return Err(error.into()),
        }
        let origin = self
            .state()
            .policy()
            .and_then(|document| match &document.policy.merge.mode {
                MergeMode::Local => None,
                MergeMode::Origin { repository, .. } => Some(repository),
            });
        let in_checkout = repositories.is_some_and(|repositories| {
            let chain = self.state().chain_commits(target);
            let standing = wf_vcs::target_standing(
                repositories.checkout,
                &repositories.bare,
                target.as_str(),
                &chain,
            );
            matches!(standing, Ok(Some(_)))
        });
        let (place, remote) = match origin {
            None => ("in wf's repository", wf_vcs::REMOTE),
            Some(repository) => {
                match git.has_branch_at(&repository.to_string(), target.as_str()) {
                    Ok(false) => {}
                    Ok(true) | Err(_) => return Ok(()),
                }
                ("at the origin", wf_vcs::ORIGIN)
            }
        };
        let push = format!("git push {remote} {target}");
        let create = format!("git branch {target} <commit>");
        let remedy = if self.session().is_some() {
            Remedy::run("ask your principal to push it from their checkout", push)
        } else if in_checkout {
            Remedy::run("push it from your checkout", push)
        } else if origin.is_some() {
            Remedy::run(
                "create it at the commit its work starts from, and push it",
                format!("{create} && {push}"),
            )
        } else {
            Remedy::run("create it at the commit its work starts from", create)
        };
        Err(advised(
            format!("there is no branch {target} {place} for the work to start from"),
            remedy,
        ))
    }

    /// Tells a running daemon that the checkout pushed a target, so it writes the push now. A
    /// daemon that is not told finds the push when it next looks, so a failure is not reported.
    fn tell_target_pushed(&self) {
        if let Source::Daemon { client, .. } = &self.source {
            let _ = client.borrow_mut().target_pushed(self.workforce);
        }
    }

    /// Before the checkout's `wf/` branches move: a remote `wf` that fetches every branch, the
    /// task branches too, fetches the policy's target alone from now on. Pulls go on without it,
    /// so a failure is not reported.
    fn fetch_policy_target_only(&self, repositories: &TargetRepositories<'_>) {
        let _ =
            wf_vcs::fetch_target_only(repositories.checkout, repositories.policy_target.as_str());
    }

    /// Where each target is in the checkout and in wf's repository, read without git: while they
    /// stay, so does [`Workspace::checkout_targets`]. Empty where that has nothing to say for
    /// lack of a checkout or a policy.
    pub fn target_tips(&self) -> Vec<wf_vcs::TargetTips> {
        let Some(repositories) = self.target_repositories() else {
            return Vec::new();
        };
        self.followed_targets()
            .into_iter()
            .map(|target| repositories.tips(target.branch))
            .collect()
    }

    /// The targets the checkout follows: the policy's first, then the others work goes into, then
    /// those it went into before, whose last merges the checkout still takes.
    fn followed_targets(&self) -> Vec<FollowedTarget<'_>> {
        let state = self.state();
        let policy_target = state.policy().map(|document| &document.policy.merge.target);
        let targets = state.targets();
        let mut followed: Vec<FollowedTarget<'_>> = policy_target
            .into_iter()
            .map(|branch| FollowedTarget {
                branch,
                named_by: TargetNamedBy::Policy,
                usage: TargetUse::InUse,
            })
            .collect();
        for listed in [TargetUse::InUse, TargetUse::Left] {
            followed.extend(
                targets
                    .iter()
                    .filter(|(branch, usage)| **usage == listed && Some(**branch) != policy_target)
                    .map(|(branch, usage)| FollowedTarget {
                        branch,
                        named_by: TargetNamedBy::Items,
                        usage: *usage,
                    }),
            );
        }
        followed
    }

    /// What there is to say about `target` standing as `standing`. A target no work goes into any
    /// more is the principal's own again: agents miss nothing of it, so only merged work that did
    /// not get into the checkout is worth a word.
    fn checkout_target(
        &self,
        repositories: &TargetRepositories<'_>,
        target: &FollowedTarget<'_>,
        standing: wf_vcs::TargetStanding,
    ) -> Option<CheckoutTarget> {
        let told = CheckoutTarget::new(
            target.branch.as_str(),
            target.named_by,
            standing,
            repositories.upstream,
        )?;
        match target.usage {
            TargetUse::InUse => Some(told),
            TargetUse::Left => (!told.warns()).then_some(told),
        }
    }

    /// How `target` stands in the checkout and in wf's repository, asked of git only when their
    /// files do not say that it is the same. Nothing when git cannot tell, or while wf's repository
    /// waits for a branch the log knows, which the daemon makes at the commit the log has.
    fn target_standing(
        &self,
        repositories: &TargetRepositories<'_>,
        target: &FollowedTarget<'_>,
    ) -> Option<wf_vcs::TargetStanding> {
        let tips = repositories.tips(target.branch);
        if tips.are_same() {
            return Some(wf_vcs::TargetStanding::Same);
        }
        if target.usage == TargetUse::Left && !tips.are_known() {
            return None;
        }
        let standing = wf_vcs::target_standing(
            repositories.checkout,
            &repositories.bare,
            target.branch.as_str(),
            &self.state().chain_commits(target.branch),
        )
        .ok()??;
        let awaited = standing == wf_vcs::TargetStanding::OnlyInCheckout
            && self.state().target_commit(target.branch).is_some();
        (!awaited).then_some(standing)
    }

    /// The checkout and wf's repository, and how the policy merges. Nothing inside a session,
    /// whose checkout is the agent's, or outside a checkout.
    fn target_repositories(&self) -> Option<TargetRepositories<'_>> {
        if self.session().is_some() {
            return None;
        }
        let merge = &self.state().policy()?.policy.merge;
        Some(TargetRepositories {
            checkout: self.checkout.as_deref()?,
            bare: wf_vcs::bare_repository(&self.data.workforce(&self.workforce)),
            upstream: wf_vcs::Upstream::from(&merge.mode),
            policy_target: &merge.target,
        })
    }

    /// When devices were last heard from and when the daemon started. Only a running daemon
    /// knows: `None` without one.
    pub fn presence(&self) -> anyhow::Result<Option<wf_core::claims::Presence>> {
        match &self.source {
            Source::Local(..) => Ok(None),
            Source::Daemon { client, .. } => {
                Ok(Some(client.borrow_mut().presence(self.workforce)?))
            }
        }
    }

    pub fn state(&self) -> &State {
        match &self.source {
            Source::Local(replica, _) => replica.state(),
            Source::Daemon { state, .. } => state,
        }
    }

    /// Connects to the daemon again, after the connection broke because it restarted, and reads
    /// the state anew.
    pub fn reconnect(&mut self) -> Result<(), Reconnect> {
        let Source::Daemon { client, state } = &mut self.source else {
            return Ok(());
        };
        let mut fresh = match self.data.connect_daemon() {
            Ok(Some(fresh)) => fresh,
            Ok(None) | Err(DataDirError::SessionWithoutDaemon(_)) => {
                return Err(Reconnect::NoDaemon);
            }
            Err(DataDirError::Client(ClientError::Proto(ProtoError::VersionMismatch {
                daemon,
                client,
            }))) => return Err(Reconnect::Refused { daemon, client }),
            Err(error) => return Err(Reconnect::Failed(error.into())),
        };
        **state = fresh
            .state(self.workforce)
            .map_err(|error| Reconnect::Failed(error.into()))?;
        *client.get_mut() = fresh;
        Ok(())
    }

    /// Fetches the state again from the daemon, to show what was written or what arrived since.
    pub fn refresh(&mut self) -> anyhow::Result<()> {
        match &mut self.source {
            Source::Daemon { client, state } => {
                **state = client.get_mut().state(self.workforce)?;
            }
            Source::Local(..) => {}
        }
        Ok(())
    }

    pub fn event(&self, id: &EventId) -> anyhow::Result<Option<Event>> {
        match &self.source {
            Source::Local(replica, _) => Ok(replica.store().event(id)?),
            Source::Daemon { client, .. } => Ok(client.borrow_mut().event(self.workforce, *id)?),
        }
    }

    /// The events from position `from` of the log on, in the order this machine applied them.
    pub fn events_since(&self, from: u64) -> anyhow::Result<Vec<Event>> {
        match &self.source {
            Source::Local(replica, _) => Ok(replica.store().log_since(from)?),
            Source::Daemon { client, .. } => {
                Ok(client.borrow_mut().events_since(self.workforce, from)?)
            }
        }
    }

    /// Whether the daemon serves this workspace, so that what others write shows up in it.
    pub fn follows_daemon(&self) -> bool {
        match &self.source {
            Source::Daemon { .. } => true,
            Source::Local(..) => false,
        }
    }

    /// Every event, in the order this machine applied them. That is a causal order, except that
    /// a fork has the history it was made from newest event first.
    pub fn events(&self) -> anyhow::Result<Vec<Event>> {
        match &self.source {
            Source::Local(replica, _) => Ok(replica.store().log_since(0)?),
            Source::Daemon { client, .. } => Ok(client.borrow_mut().events(self.workforce)?),
        }
    }

    /// The events that can show in the activity of any of `items`, in the order this machine
    /// applied them: one read of the log for all of them.
    pub fn item_events(&self, items: &[ItemId]) -> anyhow::Result<Vec<Event>> {
        match &self.source {
            Source::Local(replica, _) => Ok(replica
                .store()
                .log_since(0)?
                .into_iter()
                .filter(|event| {
                    items
                        .iter()
                        .any(|item| replica.state().can_be_activity_of(*item, event))
                })
                .collect()),
            Source::Daemon { client, .. } => Ok(client
                .borrow_mut()
                .item_events(self.workforce, items.to_vec())?),
        }
    }

    /// The events that defined or removed `agent`, in the order this machine applied them.
    pub fn agent_events(&self, agent: &AgentId) -> anyhow::Result<Vec<Event>> {
        match &self.source {
            Source::Local(replica, _) => Ok(replica
                .store()
                .log_since(0)?
                .into_iter()
                .filter(|event| replica.state().agent_change(agent, event).is_some())
                .collect()),
            Source::Daemon { client, .. } => Ok(client
                .borrow_mut()
                .agent_events(self.workforce, agent.clone())?),
        }
    }

    /// Checks the policy rules, signs with this machine's device key and stores the event; the
    /// state then shows it.
    pub fn author(&mut self, body: EventBody) -> anyhow::Result<Event> {
        let event = self.author_without_refresh(body)?;
        self.refresh()?;
        Ok(event)
    }

    /// Like [`Self::author`], but the state does not show the event until [`Self::refresh`]: a
    /// command that writes several events refreshes once, after the last.
    pub fn author_without_refresh(&mut self, body: EventBody) -> anyhow::Result<Event> {
        match &mut self.source {
            Source::Local(replica, signer) => {
                Ok(replica.author(signer, self.actor.clone(), wf_store::now_ms(), body)?)
            }
            Source::Daemon { client, .. } => Ok(client.get_mut().author(self.workforce, body)?),
        }
    }

    /// Marks what is `unread` on `item` read. Returns the events that say so.
    pub fn mark_read(&mut self, item: ItemId, unread: Unread) -> anyhow::Result<Vec<Event>> {
        let mut events = Vec::new();
        for mark in unread.marks(item) {
            events.push(self.author_without_refresh(mark)?);
        }
        self.refresh()?;
        Ok(events)
    }

    pub fn workforce(&self) -> WorkforceId {
        self.workforce
    }

    /// Starts a work session of `agent` on `item`. Sessions run in the daemon.
    pub fn start_session(
        &mut self,
        agent: wf_core::name::AgentName,
        item: TaskId,
        step: Option<wf_core::name::ReviewStepName>,
    ) -> anyhow::Result<SessionId> {
        let workforce = self.workforce;
        let (client, state) = self.daemon("start sessions")?;
        let session = client.start_session(workforce, agent, item, step)?;
        *state = client.state(workforce)?;
        Ok(session)
    }

    /// The permission requests that wait for the principal. Only a running daemon holds any.
    pub fn held_permissions(&self) -> anyhow::Result<Vec<HeldPermission>> {
        match &self.source {
            Source::Local(..) => Ok(Vec::new()),
            Source::Daemon { client, .. } => Ok(client.borrow_mut().permissions(self.workforce)?),
        }
    }

    /// What the caches in the agent repositories take, as the daemon last checked them against its budget;
    /// nothing without a daemon, or when the machine config sets no budget.
    pub fn cache_usage(&self) -> anyhow::Result<Option<CacheUsage>> {
        match &self.source {
            Source::Local(..) => Ok(None),
            Source::Daemon { client, .. } => Ok(client.borrow_mut().cache_usage(self.workforce)?),
        }
    }

    /// The work of `item` as the device of its live session shows it, which the daemon asks for;
    /// `None` without a daemon. `since` is where the work was in the answer the caller last had.
    pub fn live_diff(
        &self,
        item: TaskId,
        since: Option<wf_net::WorkAt>,
    ) -> anyhow::Result<Option<LiveDiff>> {
        match &self.source {
            Source::Local(..) => Ok(None),
            Source::Daemon { client, .. } => Ok(Some(client.borrow_mut().live_diff(
                self.workforce,
                item,
                since,
            )?)),
        }
    }

    /// The work on `item` at the snapshot `at` of a comment, which the daemon asks the device of
    /// its session for; `None` without a daemon.
    pub fn snapshot_diff(
        &self,
        item: TaskId,
        at: wf_core::session::CommentSnapshot,
    ) -> anyhow::Result<Option<SnapshotDiff>> {
        match &self.source {
            Source::Local(..) => Ok(None),
            Source::Daemon { client, .. } => Ok(Some(client.borrow_mut().snapshot_diff(
                self.workforce,
                item,
                at,
            )?)),
        }
    }

    /// What the snapshot `snapshot` of `session` on `item` changed against `against`, which the
    /// daemon asks the device of the session for; `None` without a daemon.
    pub fn snapshot_changes(
        &self,
        item: TaskId,
        session: SessionId,
        against: wf_core::session::GitOid,
        snapshot: wf_core::session::GitOid,
    ) -> anyhow::Result<Option<ChangesDiff>> {
        match &self.source {
            Source::Local(..) => Ok(None),
            Source::Daemon { client, .. } => Ok(Some(client.borrow_mut().snapshot_changes(
                self.workforce,
                item,
                session,
                against,
                snapshot,
            )?)),
        }
    }

    /// Has the daemon follow the transcript of `session`, a session of another device, for some
    /// seconds more, keeping a copy of it at [`DataDir::transcript_copy`]: what the copy came to
    /// so far. `None` without a daemon, which fetches it.
    pub fn follow_transcript(&self, session: SessionId) -> anyhow::Result<Option<TranscriptCopy>> {
        match &self.source {
            Source::Local(..) => Ok(None),
            Source::Daemon { client, .. } => Ok(Some(
                client
                    .borrow_mut()
                    .follow_transcript(self.workforce, session)?,
            )),
        }
    }

    /// What is wrong with the machine, as the daemon learnt it; nothing without a daemon.
    pub fn machine_faults(&self) -> anyhow::Result<MachineFaults> {
        match &self.source {
            Source::Local(..) => Ok(MachineFaults::default()),
            Source::Daemon { client, .. } => {
                Ok(client.borrow_mut().machine_faults(self.workforce)?)
            }
        }
    }

    /// The approved work on its way to the target branch through the merge task of the daemon, in
    /// the order it is merged; none without a daemon, which merges.
    pub fn merges(&self) -> anyhow::Result<Vec<MergeProgress>> {
        match &self.source {
            Source::Local(..) => Ok(Vec::new()),
            Source::Daemon { client, .. } => Ok(client.borrow_mut().merges(self.workforce)?),
        }
    }

    /// Has the daemon try the merge of `item`, which it could not make, now instead of when its
    /// wait is over.
    pub fn retry_merge(&self, item: TaskId) -> anyhow::Result<()> {
        match &self.source {
            Source::Local(..) => Err(anyhow!("no daemon runs, which merges")),
            Source::Daemon { client, .. } => {
                Ok(client.borrow_mut().retry_merge(self.workforce, item)?)
            }
        }
    }

    /// The commits the log names that the daemon has not got yet; none without a daemon.
    pub fn awaited_commits(&self) -> anyhow::Result<Vec<wf_core::commits::AwaitedCommit>> {
        match &self.source {
            Source::Local(..) => Ok(Vec::new()),
            Source::Daemon { client, .. } => {
                Ok(client.borrow_mut().awaited_commits(self.workforce)?)
            }
        }
    }

    pub fn answer_permission(
        &mut self,
        session: SessionId,
        since_ms: u64,
        answer: Permission,
    ) -> anyhow::Result<HeldPermission> {
        let workforce = self.workforce;
        let (client, _) = self.daemon("answer permission requests")?;
        Ok(client.answer_permission(workforce, session, since_ms, answer)?)
    }

    /// Ends the session this process works in, which runs in the daemon.
    pub fn end_session(&mut self, finish: Finish) -> anyhow::Result<EndAnswer> {
        let workforce = self.workforce;
        let (client, state) = self.daemon("end sessions")?;
        let answer = client.end_session(workforce, finish)?;
        *state = client.state(workforce)?;
        Ok(answer)
    }

    /// The commit the target branch is at, from the daemon.
    pub fn target_commit(&mut self, item: TaskId) -> anyhow::Result<CommitId> {
        let workforce = self.workforce;
        let (client, _) = self.daemon("ask for the target")?;
        Ok(client.target_commit(workforce, item)?)
    }

    /// Takes `revision` of wf's repository, a rewrite of `target`, as where that is; returns the
    /// commit it names.
    pub fn adopt_target(
        &mut self,
        target: &BranchName,
        revision: &str,
    ) -> anyhow::Result<CommitId> {
        let workforce = self.workforce;
        // Only the daemon writes the move, so without one nothing else is worth looking at.
        self.daemon("adopt a rewrite of the target")?;
        let Some(commit) = self.repository()?.find_commit(revision)? else {
            return Err(advised(
                format!("`{revision}` names no commit in wf's repository"),
                Remedy::run(
                    "push the rewrite to a branch of `wf` first",
                    "git push wf <branch>",
                ),
            ));
        };
        let (client, state) = self.daemon("adopt a rewrite of the target")?;
        client.adopt_target(workforce, target.clone(), commit)?;
        *state = client.state(workforce)?;
        Ok(commit)
    }

    /// Stops a session that runs in the daemon now; `after` keeps its item from starting again.
    /// Returns the blocker the stop left on the item, if it left one.
    pub fn stop_session(
        &mut self,
        session: SessionId,
        after: AfterStop,
    ) -> anyhow::Result<Option<CommentId>> {
        self.ensure_runs_here(session)?;
        let workforce = self.workforce;
        let (client, state) = self.daemon("stop sessions")?;
        client.stop_session(workforce, session, after)?;
        *state = client.state(workforce)?;
        Ok(state.session(session).and_then(|stopped| {
            let because = stopped.ended()?.because?;
            (state.stop_blocker(stopped.task(), &stopped.role()) == Some(because))
                .then_some(because)
        }))
    }

    /// Refuses a session of another machine, which only that machine stops at once, with what
    /// can be done about it from here.
    fn ensure_runs_here(&self, id: SessionId) -> anyhow::Result<()> {
        let state = self.state();
        let Some(session) = state
            .session(id)
            .filter(|session| session.device() != self.device_key())
        else {
            return Ok(());
        };
        let device = state.device_name(session.device());
        let short = id.short();
        if !session.is_live() {
            return Err(anyhow!("session {short} ran on {device} and has ended"));
        }
        let item = session.task().short();
        Err(advised(
            format!("session {short} runs on {device}, and only that machine can stop it"),
            Remedy::run(
                format!(
                    "run `wf session stop {short}` on {device}, or cancel #{item} from here, \
                     which stops the session after its current turn"
                ),
                format!("wf task cancel {item}"),
            ),
        ))
    }

    fn daemon(&mut self, what: &str) -> anyhow::Result<(&mut DaemonClient, &mut State)> {
        match &mut self.source {
            Source::Daemon { client, state } => Ok((client.get_mut(), state)),
            Source::Local(..) => Err(advised(
                format!("only the daemon can {what}, and it does not run"),
                Remedy::run("start it", "wf daemon start"),
            )),
        }
    }

    /// Founds the fork that `genesis` starts from this workforce, with its history, in the store
    /// of whoever owns the stores of this machine.
    pub fn create_fork(&mut self, genesis: Event) -> anyhow::Result<()> {
        match &mut self.source {
            Source::Local(replica, signer) => {
                let child = genesis.id().into();
                let store = RedbStore::open(store_path(&self.data, &child)?)?;
                Replica::create_fork(store, genesis, replica, signer, wf_store::now_ms())?;
                Ok(())
            }
            Source::Daemon { client, .. } => {
                client.get_mut().fork(self.workforce, genesis)?;
                Ok(())
            }
        }
    }

    /// The key that signs what only the principal may change.
    pub fn principal_signer(&self) -> anyhow::Result<PrincipalSigner> {
        let signer = self.data.principal(&self.workforce)?.ok_or_else(|| {
            advised("this machine has no principal key for this workforce, so it cannot sign invites, policy changes, renames or forks", Remedy::new("run this on a machine that has it"))
        })?;
        if signer.key() != self.principal {
            bail!("the principal key on this machine belongs to someone else");
        }
        Ok(signer)
    }

    /// The item, a task or a bundle, whose id starts with `text`.
    pub fn resolve_item(&self, text: &str) -> anyhow::Result<ItemId> {
        Ok(self.state().resolver().item(text.trim_start_matches('#'))?)
    }

    /// The task whose id starts with `text`.
    pub fn resolve_task(&self, text: &str) -> anyhow::Result<TaskId> {
        let item = self.resolve_item(text)?;
        self.state()
            .task_id(item)
            .ok_or_else(|| anyhow!("#{} is not a task", item.short()))
    }

    /// The bundle whose id starts with `text`.
    pub fn resolve_bundle(&self, text: &str) -> anyhow::Result<BundleId> {
        let item = self.resolve_item(text)?;
        self.state()
            .bundle_id(item)
            .ok_or_else(|| anyhow!("#{} is not a bundle", item.short()))
    }
}
