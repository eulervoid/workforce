//! `wf agent`: the agents of the principal and where they run.

use std::collections::BTreeSet;

use anyhow::{Context, anyhow};
use wf_core::autonomy::Autonomy;
use wf_core::event::{AgentDefined, AgentRemoved, Event, EventBody};
use wf_core::identity::PrincipalKey;
use wf_core::name::AgentName;
use wf_core::remedy::Remedy;
use wf_core::resolve::MentionTarget;
use wf_core::session::{AgentRole, AgentRoles};
use wf_core::state::{AgentDefinition, State};
use wf_core::validate::OneOf;

use super::{Done, done, edit_until_valid, emit};
use crate::agent_draft::{AgentDraft, AgentEdits, NewAgentDraft, written_instructions};
use crate::cli::*;
use crate::interactive::Mode;
use crate::render;
use crate::report::advised;
use crate::view::{self};
use crate::workspace::Workspace;
use wf_core::autonomy::StartMode;

pub(super) fn agent(
    json: bool,
    mode: Mode,
    command: AgentCommand,
    workspace: &mut Workspace,
) -> anyhow::Result<()> {
    let principal = workspace.principal();
    match command {
        AgentCommand::List => {
            let agents = view::agent_views(workspace.state());
            emit(json, &agents, |agents| render::agents(agents))
        }
        AgentCommand::Show { agent } => {
            let state = workspace.state();
            let id = state
                .agents()
                .map(|(id, _)| id)
                .find(|id| {
                    (id.principal == principal && id.name.as_str() == agent)
                        || view::mention_label(state, &MentionTarget::Agent((*id).clone())) == agent
                })
                .cloned()
                .ok_or_else(|| {
                    let all = state.agents().map(|(id, _)| {
                        view::mention_label(state, &MentionTarget::Agent(id.clone()))
                    });
                    anyhow!("there is no agent `{agent}`; {}", OneOf::new(all))
                })?;
            let events = workspace.agent_events(&id)?;
            let detail = view::agent_detail(
                workspace.state(),
                &id,
                &events,
                Some(workspace.device_key()),
            )
            .context("a listed agent is defined")?;
            emit(json, &detail, render::agent_detail)
        }
        AgentCommand::Add(args) => {
            let name = match args.name {
                Some(name) => name,
                None => free_name(workspace.state()),
            };
            if workspace.state().agent(&name, principal).is_some() {
                return Err(exists(&name));
            }
            let autonomy = args.autonomy.applied_to(Autonomy::default());
            let roles = roles(args.roles).unwrap_or_default();
            let instructions = args.instructions.as_deref().and_then(written_instructions);
            let Some(harness) = args.harness else {
                if mode != Mode::Interactive {
                    return Err(advised(
                        "missing --harness",
                        Remedy::new(
                            "pass it, or run at a terminal to write the agent in your editor",
                        ),
                    ));
                }
                let new = NewAgentDraft {
                    name,
                    draft: AgentDraft {
                        harness: String::new(),
                        model: args.model,
                        capabilities: args.capabilities,
                        roles,
                        autonomy,
                        instructions,
                    },
                };
                let parse = new_agent_parser(workspace, new.clone());
                return match edit_until_valid(&new.to_markdown()?, ".md", parse)? {
                    Some(new) => {
                        let defined = create_agent(workspace, new)?;
                        done(json, defined.said?, &defined.event, None)
                    }
                    None => nothing_done(json, NOTHING_CREATED),
                };
            };
            let warning = crate::harness::check_startable(&harness, args.harness_unknown_here)?;
            let agent = AgentDefined {
                name,
                harness,
                model: args.model,
                capabilities: args.capabilities,
                roles,
                autonomy,
                instructions,
            };
            let what = format!("defined agent {}", agent.name);
            let defined = define(workspace, agent, warned(what, warning))?;
            done(json, defined.said?, &defined.event, None)
        }
        AgentCommand::Remove { name } => {
            let state = workspace.state();
            agent_of(state, principal, &name)?;
            let live = state
                .sessions()
                .filter(|session| {
                    session.is_live()
                        && session.agent().principal == principal
                        && session.agent().name == name
                })
                .count();
            if live > 0 {
                return Err(advised(
                    format!("{name} has {live} live session(s)"),
                    Remedy::run("stop them first", "wf session stop"),
                ));
            }
            let event =
                workspace.author(EventBody::AgentRemoved(AgentRemoved { name: name.clone() }))?;
            done(json, format!("removed agent {name}"), &event, None)
        }
        AgentCommand::Edit(args) => {
            let current = agent_of(workspace.state(), principal, &args.name)?.clone();
            if args.changes_nothing() {
                if mode != Mode::Interactive {
                    return Err(advised(
                        "nothing to change",
                        Remedy::new("pass flags, or run at a terminal to edit in your editor"),
                    ));
                }
                let markdown = AgentDraft::of(&current).to_markdown()?;
                let opened = AgentDraft::from_markdown(&markdown)?;
                let edits = edit_until_valid(&markdown, ".md", |text| {
                    AgentDraft::from_markdown(text)?.edits(&opened)
                })?;
                return match save_agent_edits(workspace, &args.name, edits)? {
                    Some(defined) => done(json, defined.said?, &defined.event, None),
                    None => nothing_done(json, "nothing changed"),
                };
            }
            let warning = match &args.harness {
                Some(harness) => {
                    crate::harness::check_startable(harness, args.harness_unknown_here)?
                }
                None => None,
            };
            let mut autonomy = args.autonomy.applied_to(current.autonomy);
            if args.no_max_duration {
                autonomy.max_duration = None;
            }
            let what = format!("updated agent {}", args.name);
            let agent = AgentDefined {
                name: args.name,
                harness: args.harness.unwrap_or(current.harness),
                model: if args.no_model {
                    None
                } else {
                    args.model.or(current.model)
                },
                capabilities: if args.no_capabilities || !args.capabilities.is_empty() {
                    args.capabilities
                } else {
                    current.capabilities
                },
                roles: roles(args.roles).unwrap_or(current.roles),
                autonomy,
                instructions: match args.instructions {
                    Some(text) => written_instructions(&text),
                    None => current.instructions,
                },
            };
            let defined = define(workspace, agent, warned(what, warning))?;
            done(json, defined.said?, &defined.event, None)
        }
    }
}

/// What is said when the draft of a new agent comes back as it was opened.
pub(crate) const NOTHING_CREATED: &str = "nothing created: the draft is as it was";

/// Says `message` of a command that wrote no event.
fn nothing_done(json: bool, message: &str) -> anyhow::Result<()> {
    emit(
        json,
        &Done {
            message: message.to_owned(),
            event: None,
            session: None,
            item: None,
        },
        |done| format!("{}\n", done.message),
    )
}

/// A name no agent in the workforce has.
pub(crate) fn free_name(state: &State) -> AgentName {
    let taken: Vec<AgentName> = state.agents().map(|(id, _)| id.name.clone()).collect();
    crate::agent_names::free(&taken)
}

fn exists(name: &AgentName) -> anyhow::Error {
    advised(
        format!("agent `{name}` already exists"),
        Remedy::run("change it", format!("wf agent edit {name}")),
    )
}

/// The agent `name` of `principal`, or an error that lists the ones they have.
fn agent_of<'a>(
    state: &'a State,
    principal: PrincipalKey,
    name: &AgentName,
) -> anyhow::Result<&'a AgentDefinition> {
    state.agent(name, principal).ok_or_else(|| {
        let yours = state
            .agents()
            .filter(|(id, _)| id.principal == principal)
            .map(|(id, _)| id.name.clone());
        anyhow!("there is no agent `{name}`; {}", OneOf::new(yours))
    })
}

/// Reads the draft of a new agent opened as `opened`: the agent it defines, or `None` when nothing
/// was written in it. A name the principal already gave to an agent is refused.
pub(crate) fn new_agent_parser(
    workspace: &Workspace,
    opened: NewAgentDraft,
) -> impl Fn(&str) -> anyhow::Result<Option<AgentDefined>> + use<> {
    let principal = workspace.principal();
    let taken: BTreeSet<AgentName> = workspace
        .state()
        .agents()
        .filter(|(id, _)| id.principal == principal)
        .map(|(id, _)| id.name.clone())
        .collect();
    move |text| {
        let new = NewAgentDraft::from_markdown(text)?;
        if new == opened {
            return Ok(None);
        }
        if taken.contains(&new.name) {
            return Err(exists(&new.name));
        }
        new.defined().map(Some)
    }
}

/// An agent whose definition was written.
pub(crate) struct Defined {
    pub event: Event,
    /// What to say of it, or what failed after the definition was written.
    pub said: anyhow::Result<String>,
}

/// Creates the agent a draft describes, unless one was given its name while it was written.
pub(crate) fn create_agent(
    workspace: &mut Workspace,
    agent: AgentDefined,
) -> anyhow::Result<Defined> {
    workspace.refresh()?;
    let principal = workspace.principal();
    if workspace.state().agent(&agent.name, principal).is_some() {
        return Err(exists(&agent.name));
    }
    let what = format!("defined agent {}", agent.name);
    define(workspace, agent, what)
}

/// Makes `edits` to the agent `name` of the principal as it is now, which others may have changed
/// while the draft was written. `None` when that changes nothing.
pub(crate) fn save_agent_edits(
    workspace: &mut Workspace,
    name: &AgentName,
    edits: AgentEdits,
) -> anyhow::Result<Option<Defined>> {
    workspace.refresh()?;
    let current = agent_of(workspace.state(), workspace.principal(), name)?;
    let edited = edits.applied_to(current.clone());
    if edited == *current {
        return Ok(None);
    }
    let agent = defined_as(name.clone(), edited);
    define(workspace, agent, format!("updated agent {name}")).map(Some)
}

/// Makes the one change `edit` to the agent `name` of the principal as it is now, and says what
/// `edit` says it did. `None` when it changes nothing. Unlike [`save_agent_edits`], this device
/// starts to run the agent only when the change is that it starts automatically: the principal may
/// have taken it off this device.
pub(crate) fn change_agent(
    workspace: &mut Workspace,
    name: &AgentName,
    edit: impl FnOnce(&AgentDefinition) -> anyhow::Result<(AgentDefinition, String)>,
) -> anyhow::Result<Option<Defined>> {
    workspace.refresh()?;
    let current = agent_of(workspace.state(), workspace.principal(), name)?;
    let (edited, what) = edit(current)?;
    if edited == *current {
        return Ok(None);
    }
    let start_changed = edited.autonomy.start != current.autonomy.start;
    let agent = defined_as(name.clone(), edited);
    if start_changed {
        return define(workspace, agent, what).map(Some);
    }
    let event = workspace.author_without_refresh(EventBody::AgentDefined(agent))?;
    Ok(Some(Defined {
        event,
        said: Ok(what),
    }))
}

/// The event that defines the agent `name` as `definition`.
fn defined_as(name: AgentName, definition: AgentDefinition) -> AgentDefined {
    let AgentDefinition {
        harness,
        model,
        capabilities,
        roles,
        autonomy,
        instructions,
    } = definition;
    AgentDefined {
        name,
        harness,
        model,
        capabilities,
        roles,
        autonomy,
        instructions,
    }
}

/// Writes the definition of `agent`, which `what` says, and has this device run it if it starts
/// automatically.
fn define(workspace: &mut Workspace, agent: AgentDefined, what: String) -> anyhow::Result<Defined> {
    let (name, start) = (agent.name.clone(), agent.autonomy.start);
    let event = workspace.author_without_refresh(EventBody::AgentDefined(agent))?;
    let said = hosting_note(workspace, &name, start, &what).with_context(|| format!("{what}, but"));
    Ok(Defined { event, said })
}

/// The roles `--role` gave, or `None` when it was left out.
fn roles(given: Vec<AgentRole>) -> Option<AgentRoles> {
    given.into_iter().collect::<BTreeSet<_>>().try_into().ok()
}

/// `message`, followed by the warning about the harness when there is one.
fn warned(message: String, warning: Option<String>) -> String {
    match warning {
        Some(warning) => format!("{message}\nwarning: {warning}"),
        None => message,
    }
}

/// An agent that starts automatically is of no use until a device runs it, so this device does,
/// and `message` says so.
fn hosting_note(
    workspace: &mut Workspace,
    agent: &AgentName,
    start: StartMode,
    message: &str,
) -> anyhow::Result<String> {
    match start {
        StartMode::Auto if crate::devices::host_here(workspace, agent)? => Ok(format!(
            "{message}; this device runs it, `wf device edit --agent` changes that"
        )),
        StartMode::Auto | StartMode::Manual => Ok(message.to_owned()),
    }
}
