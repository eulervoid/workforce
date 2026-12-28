//! `wf device` and `wf members`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use anyhow::{Context, bail};
use jiff::Timestamp;
use serde::Serialize;
use wf_core::claims::Presence;
use wf_core::event::{DeviceProfile, EventBody};
use wf_core::identity::{Actor, DeviceKey, PrincipalKey, Role};
use wf_core::name::AgentName;
use wf_core::remedy::Remedy;
use wf_core::removal::Removal;
use wf_core::state::{Member, State};

use crate::cli::{DeviceCommand, DeviceEditArgs};
use crate::commands::emit;
use crate::interactive::Mode;
use crate::network::parse_agents;
use crate::render;
use crate::report::advised;
use crate::view::{DevicePresence, timestamp_ms};
use crate::workspace::Workspace;

#[derive(Serialize)]
pub struct DeviceView {
    pub device: String,
    pub name: Option<String>,
    pub principal: String,
    pub hardware: Option<String>,
    pub max_sessions: Option<u32>,
    pub agents: BTreeMap<String, u32>,
    #[serde(flatten)]
    pub presence: DevicePresence,
    pub flags: Vec<String>,
}

/// The devices of the workforce as `wf device list` shows them; `presence` is what the daemon
/// knows of which are there, at `now_ms`.
pub fn device_views(
    state: &State,
    own: DeviceKey,
    presence: Option<&Presence>,
    now_ms: u64,
) -> Vec<DeviceView> {
    let mut devices: Vec<DeviceView> = state
        .devices()
        .map(|info| {
            let mut flags = Vec::new();
            if let Some(seq) = info.equivocated {
                flags.push(format!("equivocated at seq {seq}"));
            }
            if info.invite_redeemed_twice {
                flags.push("invite redeemed twice".to_string());
            }
            DeviceView {
                device: info.device.to_string(),
                name: info.profile.map(|profile| profile.name.clone()),
                principal: state.actor_label(&wf_core::identity::Actor::Principal(info.principal)),
                hardware: info.profile.map(|profile| profile.hardware.clone()),
                max_sessions: info.profile.map(|profile| profile.max_sessions),
                agents: info
                    .profile
                    .map(|profile| {
                        profile
                            .agents
                            .iter()
                            .map(|(agent, sessions)| (agent.to_string(), *sessions))
                            .collect()
                    })
                    .unwrap_or_default(),
                presence: DevicePresence::of(state, info.device, Some(own), presence, now_ms),
                flags,
            }
        })
        .collect();
    // The removed ones last.
    devices.sort_by(|one, other| {
        let order = |view: &DeviceView| matches!(view.presence, DevicePresence::Removed { .. });
        (order(one), &one.principal, &one.name, &one.device).cmp(&(
            order(other),
            &other.principal,
            &other.name,
            &other.device,
        ))
    });
    devices
}

#[derive(Serialize)]
pub struct MemberView {
    pub handle: String,
    pub principal: String,
    /// The role they have, or had until they were removed.
    pub role: Role,
    pub devices: Vec<String>,
    pub flags: Vec<String>,
    /// The keys they had before, which were removed and replaced.
    pub replaced_keys: Vec<ReplacedKeyView>,
    /// Who removed them and when; null for a member.
    pub removed: Option<MemberRemovalView>,
}

#[derive(Serialize)]
pub struct ReplacedKeyView {
    pub principal: String,
    #[serde(flatten)]
    pub removed: MemberRemovalView,
}

/// `removed by @ada`, and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MemberRemovalView {
    pub by: String,
    pub at: Timestamp,
}

impl MemberRemovalView {
    pub fn of(state: &State, removal: &Removal) -> Self {
        Self {
            by: state.actor_label(&Actor::Principal(removal.by())),
            at: timestamp_ms(removal.stamp.hlc.wall_ms()),
        }
    }
}

/// The members, and after them those who were removed.
pub fn member_views(state: &State) -> Vec<MemberView> {
    let view = |principal: &PrincipalKey, member: &Member, removal: Option<&Removal>| MemberView {
        handle: format!("@{}", member.handle),
        principal: principal.to_string(),
        role: member.role,
        // A member invite that leaked and was redeemed twice, by principals who could not
        // see each other.
        flags: if removal.is_none() && state.shares_handle(principal) {
            vec![format!(
                "another member is @{} too: remove one with `wf members remove {}`",
                member.handle,
                principal.fmt_short()
            )]
        } else {
            Vec::new()
        },
        // Those of a member who was removed went with them.
        devices: state
            .devices()
            .filter(|info| info.principal == *principal)
            .filter(|info| removal.is_some() || info.removed.is_none())
            .map(|info| state.device_name(info.device))
            .collect(),
        replaced_keys: state
            .replaced_keys(*principal)
            .map(|(replaced, removal)| ReplacedKeyView {
                principal: replaced.to_string(),
                removed: MemberRemovalView::of(state, removal),
            })
            .collect(),
        removed: removal.map(|removal| MemberRemovalView::of(state, removal)),
    };
    let members = state
        .members()
        .map(|(principal, member)| view(principal, member, None));
    let former = state
        .former_members()
        .map(|(principal, member, removal)| view(principal, member, Some(removal)));
    members.chain(former).collect()
}

pub fn members(json: bool, workspace: &Workspace) -> anyhow::Result<()> {
    emit(json, &member_views(workspace.state()), |members| {
        render::members(members)
    })
}

pub fn device(
    json: bool,
    mode: Mode,
    command: DeviceCommand,
    mut workspace: Workspace,
) -> anyhow::Result<()> {
    match command {
        DeviceCommand::List => {
            let views = device_views(
                workspace.state(),
                workspace.device_key(),
                workspace.presence()?.as_ref(),
                wf_store::now_ms(),
            );
            emit(json, &views, |views| render::devices(views))
        }
        DeviceCommand::Edit(args) => edit(json, &mut workspace, args),
        DeviceCommand::Remove(args) => crate::remove::remove_device(json, mode, workspace, &args),
        DeviceCommand::AllowedSigners => {
            let lines = allowed_signers(workspace.state())?;
            emit(json, &lines, |lines| {
                lines.iter().map(|line| format!("{line}\n")).collect()
            })
        }
    }
}

/// The devices whose name is `text` or whose key starts with it. A machine that took the place of a
/// removed one often has its name: the removed one is meant only when no other matches.
pub(crate) fn matching_devices(state: &State, text: &str) -> Vec<DeviceKey> {
    let wanted = text.to_lowercase();
    let by_key = wanted.len() >= wf_core::id::MIN_PREFIX_LEN;
    let (removed, bound): (Vec<_>, Vec<_>) = state
        .devices()
        .filter(|info| {
            info.profile
                .is_some_and(|profile| profile.name.to_lowercase() == wanted)
                || (by_key && info.device.to_string().starts_with(&wanted))
        })
        .map(|info| info.device)
        .partition(|device| state.is_removed(*device));
    if bound.is_empty() { removed } else { bound }
}

/// A device by its name or the start of its key, as `wf device list` shows them.
pub(crate) fn resolve_device(state: &State, text: &str) -> anyhow::Result<DeviceKey> {
    let matches = matching_devices(state, text);
    match matches.as_slice() {
        [device] => Ok(*device),
        [] => Err(advised(
            format!("there is no device `{text}`"),
            Remedy::run("see the devices", "wf device list"),
        )),
        several => Err(advised(
            format!("`{text}` names {} devices", several.len()),
            Remedy::new("use more of its key"),
        )),
    }
}

/// One allowed-signers line per bound device, for `<handle>@<device name>`.
fn allowed_signers(state: &State) -> anyhow::Result<Vec<String>> {
    state
        .devices()
        .map(|info| {
            // Also of a member who was removed: they signed the merges they made.
            let label = state.principal_label(&info.principal);
            let handle = label.strip_prefix('@').unwrap_or(&label);
            let name: String = info
                .profile
                .map_or_else(|| info.device.fmt_short(), |profile| profile.name.clone())
                .chars()
                .map(|character| {
                    if character.is_alphanumeric() || matches!(character, '-' | '_' | '.') {
                        character
                    } else {
                        '-'
                    }
                })
                .collect();
            Ok(wf_vcs::signing::allowed_signer(
                &format!("{handle}@{name}"),
                info.device,
            )?)
        })
        .collect()
}

/// Lets this device run the agent (one session at a time) unless it already says how many. Returns
/// whether the profile changed. A device without a profile is left alone.
pub fn host_here(workspace: &mut Workspace, agent: &AgentName) -> anyhow::Result<bool> {
    let own = workspace.device_key();
    let Some(mut profile) = workspace
        .state()
        .devices()
        .find(|info| info.device == own)
        .and_then(|info| info.profile.cloned())
    else {
        return Ok(false);
    };
    if profile.agents.contains_key(agent) {
        return Ok(false);
    }
    profile.agents.insert(agent.clone(), 1);
    workspace.author(EventBody::DeviceProfile(profile))?;
    Ok(true)
}

/// Sets how many sessions of `agent` this device runs at once, as `wf device edit --agent` does,
/// and leaves its other agents as they are now; with `None` it stops running the agent. Returns the
/// profile written, or `None` when it said so already.
pub fn set_sessions_here(
    workspace: &mut Workspace,
    agent: &AgentName,
    sessions: Option<NonZeroU32>,
) -> anyhow::Result<Option<DeviceProfile>> {
    workspace.refresh()?;
    let mut profile = own_profile(workspace)?;
    let had = profile.agents.get(agent).copied().and_then(NonZeroU32::new);
    if had == sessions {
        return Ok(None);
    }
    match sessions {
        Some(sessions) => profile.agents.insert(agent.clone(), sessions.get()),
        None => profile.agents.remove(agent),
    };
    workspace.author_without_refresh(EventBody::DeviceProfile(profile.clone()))?;
    Ok(Some(profile))
}

/// What this device says about itself, or what an edit starts from when it says nothing yet.
fn own_profile(workspace: &Workspace) -> anyhow::Result<DeviceProfile> {
    let own = workspace.device_key();
    let current = workspace
        .state()
        .devices()
        .find(|info| info.device == own)
        .context("this device is not bound")?
        .profile
        .cloned();
    Ok(current.unwrap_or_else(|| DeviceProfile {
        name: own.fmt_short(),
        hardware: String::new(),
        agents: BTreeMap::new(),
        max_sessions: 1,
    }))
}

fn edit(json: bool, workspace: &mut Workspace, args: DeviceEditArgs) -> anyhow::Result<()> {
    let mut profile = own_profile(workspace)?;
    let unchanged = args.name.is_none()
        && args.hardware.is_none()
        && args.max_sessions.is_none()
        && args.agents.is_empty();
    if unchanged {
        return Err(advised(
            "nothing to change",
            Remedy::new("pass --name, --hardware, --max-sessions or --agent"),
        ));
    }
    if let Some(name) = args.name {
        if name.trim().is_empty() {
            bail!("the device name must not be empty");
        }
        profile.name = name;
    }
    if let Some(hardware) = args.hardware {
        profile.hardware = crate::network::hardware(&hardware)?;
    }
    if let Some(max_sessions) = args.max_sessions {
        profile.max_sessions = max_sessions;
    }
    if !args.agents.is_empty() {
        profile.agents = parse_agents(&args.agents)?;
    }
    let message = format!("updated device {}", profile.name);
    let event = workspace.author(EventBody::DeviceProfile(profile))?;
    emit(
        json,
        &crate::commands::Done {
            message,
            event: Some(wf_core::id::HashId::to_base32(&event.id())),
            session: None,
            item: None,
        },
        |done| format!("{}\n", done.message),
    )
}
