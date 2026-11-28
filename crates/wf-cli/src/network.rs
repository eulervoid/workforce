//! Commands that talk to other devices.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Serialize;
use wf_core::event::{DeviceProfile, EventBody, InviteCreated, InviteKind};
use wf_core::identity::{Actor, DeviceKey, InviteSigner, Signed};
use wf_core::invite::InviteCode;
use wf_core::name::{AgentName, Handle};
use wf_core::state::State;
use wf_daemon::{PeerOutcome, PeerSync, StorageHandle, peers_of, sync_all};
use wf_net::{NetError, Network, Node};
use wf_store::{DeviceBinding, RedbStore, Replica};

use crate::cli::{InviteDeviceArgs, InviteMemberArgs, JoinArgs, SyncArgs};
use crate::commands::emit;
use crate::interactive::Mode;
use crate::view::{device_label, timestamp_now};
use crate::workspace::{self, Replicated, WORKFORCE_FILE, WorkforceFile, Workspace};
use wf_daemon::DataDir;

pub(crate) async fn sync_devices(
    node: &Arc<Node<StorageHandle>>,
    workforce: wf_core::id::WorkforceId,
    devices: Vec<DeviceKey>,
    presence: Option<&std::sync::Mutex<wf_core::claims::Presence>>,
) -> Vec<PeerSync> {
    let peers = devices
        .into_iter()
        .map(|device| (device, device.fmt_short()))
        .collect();
    sync_all(node, workforce, peers, presence).await
}

#[derive(Serialize)]
pub struct PeerView {
    pub device: String,
    pub reached: bool,
    pub sent: usize,
    pub received: usize,
    pub rejected: usize,
    pub error: Option<String>,
}

impl From<&PeerSync> for PeerView {
    fn from(peer: &PeerSync) -> Self {
        match &peer.outcome {
            PeerOutcome::Synced {
                sent,
                received,
                rejected,
            } => Self {
                device: peer.label.clone(),
                reached: true,
                sent: *sent,
                received: *received,
                rejected: *rejected,
                error: None,
            },
            PeerOutcome::Unreachable(error) => Self {
                device: peer.label.clone(),
                reached: false,
                sent: 0,
                received: 0,
                rejected: 0,
                error: Some(error.clone()),
            },
        }
    }
}

#[derive(Serialize)]
pub struct SyncView {
    pub device: String,
    pub peers: Vec<PeerView>,
    pub events: usize,
    pub serving: bool,
}

fn render(view: &SyncView) -> String {
    let mut out = String::new();
    if view.peers.is_empty() {
        out.push_str("no other devices to sync with\n");
    }
    for peer in &view.peers {
        match &peer.error {
            None => out.push_str(&format!(
                "{}: sent {}, received {} events{}\n",
                peer.device,
                peer.sent,
                peer.received,
                if peer.rejected > 0 {
                    format!(" ({} rejected)", peer.rejected)
                } else {
                    String::new()
                }
            )),
            Some(error) => out.push_str(&format!("{}: unreachable ({error})\n", peer.device)),
        }
    }
    out.push_str(&format!("{} events known\n", view.events));
    out
}

pub fn network_for(relay: Option<&str>) -> anyhow::Result<Network> {
    match relay {
        None => Ok(Network::Internet),
        Some(url) => Ok(Network::InternetWithRelay(
            url.parse()
                .with_context(|| format!("`{url}` is not a relay url"))?,
        )),
    }
}

pub fn sync(json: bool, workspace: Workspace, args: SyncArgs) -> anyhow::Result<()> {
    let network = network_for(args.relay.as_deref())?;
    let store = workspace::store_path(&workspace.data, &workspace.workforce())?;
    let own = workspace.device_key();
    let (replicated, workforce) = workspace.into_replicated();
    let (replica, device) = match replicated {
        Replicated::Local(replica, device) => (*replica, device),
        Replicated::Daemon(mut client) => {
            if args.serve {
                bail!("the daemon of this machine is already serving; no need for --serve");
            }
            let peers = client.sync_now(workforce)?;
            let state = client.state(workforce)?;
            return finish(json, own, &peers, state.event_count(), false);
        }
    };
    let peers: Vec<(DeviceKey, String)> = peers_of(replica.state(), own)
        .into_iter()
        .map(|peer| (peer, device_label(replica.state(), peer)))
        .collect();
    // The storage task opens the store again, which only one replica can hold at a time.
    drop(replica);
    let storage = StorageHandle::open(store, workforce, || None, |_| {})?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let node = Arc::new(
            Node::start(&device, network)
                .await
                .context("starting the network endpoint")?,
        );
        node.serve(workforce, storage.clone());
        if args.serve {
            eprintln!(
                "serving as device {} since {}; interrupt to stop",
                own,
                timestamp_now()
            );
        }
        let results = sync_all(&node, workforce, peers, None).await;
        let events = storage
            .with(|replica| replica.state().event_count())
            .await?;
        finish(json, own, &results, events, args.serve)?;
        if args.serve {
            tokio::signal::ctrl_c().await?;
        }
        Ok(())
    })
}

fn finish(
    json: bool,
    device: DeviceKey,
    peers: &[PeerSync],
    events: usize,
    serving: bool,
) -> anyhow::Result<()> {
    let view = SyncView {
        device: device.to_string(),
        peers: peers.iter().map(PeerView::from).collect(),
        events,
        serving,
    };
    emit(json, &view, render)?;
    if !serving && !peers.is_empty() && peers.iter().all(|peer| !peer.reached()) {
        bail!("no other device could be reached");
    }
    Ok(())
}

#[derive(Serialize)]
pub struct InviteView {
    pub code: String,
    pub expires: String,
}

pub fn invite_device(
    json: bool,
    workspace: &mut Workspace,
    args: InviteDeviceArgs,
) -> anyhow::Result<()> {
    invite(json, workspace, InviteKind::Device, args.expires)
}

pub fn invite_member(
    json: bool,
    workspace: &mut Workspace,
    args: InviteMemberArgs,
) -> anyhow::Result<()> {
    let handle = Handle::new(args.handle.strip_prefix('@').unwrap_or(&args.handle))?;
    invite(json, workspace, InviteKind::Member { handle }, args.expires)
}

/// Writes an invite of `kind` that works for `expires`, and prints its code, which names this
/// device and the other devices of its principal to join through.
fn invite(
    json: bool,
    workspace: &mut Workspace,
    kind: InviteKind,
    expires: humantime::Duration,
) -> anyhow::Result<()> {
    let principal = workspace.principal_signer()?;
    let device = workspace.device_key();
    let workforce = workspace
        .state()
        .workforce_id()
        .context("the workforce has no genesis")?;
    let now = wf_store::now_ms();
    let lifetime = u64::try_from(Duration::from(expires).as_millis()).unwrap_or(u64::MAX);
    let expires_ms = now.saturating_add(lifetime);

    let joiner = match &kind {
        InviteKind::Device => "on the new machine".to_string(),
        InviteKind::Member { handle } => format!("on @{handle}'s machine"),
    };
    let secret = InviteSigner::generate(rand::random());
    let statement = InviteCreated {
        kind,
        invite: secret.key(),
        expires_ms,
    };
    let event = workspace.author(EventBody::InviteCreated(Signed::sign(
        &principal,
        Some(workforce),
        statement,
    )?))?;
    let mut bootstrap = vec![device];
    bootstrap.extend(
        peers_of(workspace.state(), device)
            .into_iter()
            .filter(|peer| workspace.state().principal_of(peer) == Some(principal.key())),
    );
    let code = InviteCode::new(workforce, event.id(), &secret, bootstrap);
    let expires = i64::try_from(expires_ms)
        .ok()
        .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
        .map_or_else(|| "unknown".to_string(), |time| time.to_string());
    emit(
        json,
        &InviteView {
            code: code.to_string(),
            expires,
        },
        |view| {
            format!(
                "{}\nvalid until {}; {joiner}, inside a clone of this repository, run:\n  wf join <code> --name <machine>\nthis machine must be online: run `wf daemon start` or `wf sync --serve`\n",
                view.code, view.expires
            )
        },
    )
}

#[derive(Serialize)]
pub struct JoinView {
    pub workforce: String,
    pub device: String,
    pub name: String,
    pub principal: String,
    pub events: usize,
    /// wf's repository of the workforce on this machine, which a checkout takes the remote `wf`
    /// from.
    pub repository: String,
}

/// The operating system and architecture of this machine, as requirements items can name.
pub(crate) fn detect_hardware() -> String {
    format!(
        "os:{}, arch:{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// Hardware as given on the command line, checked and written the way profiles keep it.
pub(crate) fn hardware(text: &str) -> anyhow::Result<String> {
    let requirements = DeviceProfile::parse_hardware(text).with_context(|| {
        format!("`{text}` is not a list of requirements such as `gpu, os:linux`")
    })?;
    Ok(requirements
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", "))
}

pub(crate) fn parse_agents(agents: &[String]) -> anyhow::Result<BTreeMap<AgentName, u32>> {
    agents
        .iter()
        .map(|text| {
            let (name, sessions) = text
                .split_once('=')
                .with_context(|| format!("`{text}` is not NAME=SESSIONS"))?;
            Ok((
                AgentName::new(name)?,
                sessions
                    .parse()
                    .with_context(|| format!("`{sessions}` is not a number"))?,
            ))
        })
        .collect()
}

fn ask_device_name() -> anyhow::Result<String> {
    use std::io::{BufRead, Write};
    eprint!("name for this machine: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub fn join(
    json: bool,
    mode: Mode,
    args: JoinArgs,
    data: DataDir,
    cwd: &Path,
) -> anyhow::Result<()> {
    let code: InviteCode = args.code.parse().context("reading the invite code")?;
    let name = match args.name {
        Some(name) => name,
        None if mode == Mode::Interactive => ask_device_name()?,
        None => bail!("pass --name to say what this machine is called"),
    };
    if name.trim().is_empty() {
        bail!("the device name must not be empty");
    }
    let profile = DeviceProfile {
        name: name.clone(),
        hardware: match args.hardware {
            Some(text) => hardware(&text)?,
            None => detect_hardware(),
        },
        agents: parse_agents(&args.agents)?,
        max_sessions: args.max_sessions,
    };
    let network = network_for(args.relay.as_deref())?;

    match workspace::find_workforce(cwd) {
        Ok((_, id)) if id != code.workforce => bail!(
            "this directory belongs to workforce {id}, but the invite is for {}",
            code.workforce
        ),
        Ok(_) => {}
        Err(_) => {
            let file = toml::to_string(&WorkforceFile { id: code.workforce })?;
            std::fs::write(cwd.join(WORKFORCE_FILE), file)?;
        }
    }
    // A daemon on this machine owns the device key, the stores and the endpoint: it joins.
    if let Some(mut client) = data.connect_daemon()? {
        client.join(code.workforce, &code, profile)?;
        let state = client.state(code.workforce)?;
        let device = data.device()?.context("the daemon has no device key")?;
        return finish_join(json, &state, device.key(), &code, name, &data);
    }

    let device = data.device_or_create()?;
    let store = workspace::store_path(&data, &code.workforce)?;
    let replica = Replica::open(RedbStore::open(&store)?, code.workforce)?;
    if replica.binding_of(device.key(), code.invite) == DeviceBinding::BoundWithoutInvite {
        bail!("this machine has already joined the workforce");
    }
    drop(replica);
    let storage = StorageHandle::open(store, code.workforce, || None, |_| {})?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let state = runtime.block_on(async {
        let node = Node::start(&device, network)
            .await
            .context("starting the network endpoint")?;
        let mut failures = Vec::new();
        let mut joined = false;
        for bootstrap in &code.bootstrap {
            let signer = device.clone();
            let invite = code.invite;
            let proof = code.prove(device.key())?;
            let profile = profile.clone();
            let author = {
                let storage = storage.clone();
                move || async move {
                    storage
                        .with(move |replica| {
                            replica.bind_device(&signer, invite, proof, profile, wf_store::now_ms())
                        })
                        .await?
                        .map_err(Into::into)
                }
            };
            let result = node
                .join(&code, wf_net::endpoint_id(*bootstrap), &storage, author)
                .await;
            match result {
                Ok(()) => {
                    joined = true;
                    break;
                }
                Err(error @ (NetError::JoinRefused { .. } | NetError::JoinAuthoring(_))) => {
                    node.shutdown().await;
                    return Err(error.into());
                }
                Err(error) => failures.push(wf_core::error_chain(&error)),
            }
        }
        node.shutdown().await;
        if !joined {
            bail!(
                "could not reach a device to join through:\n  {}",
                failures.join("\n  ")
            );
        }
        anyhow::Ok(storage.with(|replica| replica.state().clone()).await?)
    })?;
    finish_join(json, &state, device.key(), &code, name, &data)
}

fn finish_join(
    json: bool,
    state: &State,
    device: DeviceKey,
    code: &InviteCode,
    name: String,
    data: &DataDir,
) -> anyhow::Result<()> {
    let principal = state
        .principal_of(&device)
        .context("the join did not bind this device")?;
    emit(
        json,
        &JoinView {
            workforce: code.workforce.to_string(),
            device: device.to_string(),
            name,
            principal: state.actor_label(&Actor::Principal(principal)),
            events: state.event_count(),
            repository: wf_vcs::bare_repository(&data.workforce(&code.workforce))
                .display()
                .to_string(),
        },
        |view| {
            format!(
                "joined workforce {} as {} ({}) with {} events\n\
                 wf's repository is {}; the daemon keeps it current with the other devices. \
                 To work from a checkout of the project, in it run:\n  \
                 git remote add wf {}\n  git fetch wf\n",
                view.workforce,
                view.name,
                view.principal,
                view.events,
                view.repository,
                view.repository
            )
        },
    )
}

/// The name of this machine, for the device profile.
pub(crate) fn host_name() -> String {
    let name = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .trim()
        .to_owned();
    if name.is_empty() {
        "this-machine".to_owned()
    } else {
        name
    }
}
