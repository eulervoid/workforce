//! `wf owner`: the founder makes a member an owner, and takes the role back.

use anyhow::{Context, bail};
use wf_core::event::{EventBody, OwnerAdded, OwnerRemoved};
use wf_core::identity::{PrincipalKey, Role, Signed};
use wf_core::remedy::Remedy;
use wf_core::state::State;

use super::signed::author_signed;
use super::{Done, done, emit};
use crate::cli::OwnerCommand;
use crate::report::advised;
use crate::workspace::Workspace;

pub(super) fn owner(
    json: bool,
    command: &OwnerCommand,
    workspace: &mut Workspace,
) -> anyhow::Result<()> {
    if workspace.session().is_some() {
        return Err(advised(
            "an agent session cannot add or remove owners",
            Remedy::run("ask the founder to run it", "wf owner"),
        ));
    }
    let state = workspace.state();
    if state.role_of(&workspace.principal()) != Some(Role::Founder) {
        bail!("only the founder adds and removes owners, and you are not the founder");
    }
    match command {
        OwnerCommand::Add { member } => add(json, member, workspace),
        OwnerCommand::Remove { member } => remove(json, member, workspace),
    }
}

fn add(json: bool, member: &str, workspace: &mut Workspace) -> anyhow::Result<()> {
    let (principal, role) = named(workspace.state(), member)?;
    let label = workspace.state().principal_label(&principal);
    match role {
        Role::Founder => bail!("{label} is the founder, who does all that an owner does"),
        Role::Owner => return unchanged(json, format!("{label} is an owner already")),
        Role::Member => {}
    }
    let signer = workspace.principal_signer()?;
    let event = author_signed(workspace, |workforce, hlc| {
        let statement = OwnerAdded { principal, hlc };
        let signed = Signed::sign(&signer, Some(workforce), statement)?;
        Ok(EventBody::OwnerAdded(signed))
    })?;
    done(json, format!("{label} is an owner now"), &event, None)
}

fn remove(json: bool, member: &str, workspace: &mut Workspace) -> anyhow::Result<()> {
    let (principal, role) = named(workspace.state(), member)?;
    let label = workspace.state().principal_label(&principal);
    match role {
        Role::Founder => bail!("{label} is the founder, whose role does not change"),
        Role::Member => return unchanged(json, format!("{label} is not an owner")),
        Role::Owner => {}
    }
    let signer = workspace.principal_signer()?;
    let written_by = workspace.device_key();
    let event = author_signed(workspace, |workforce, hlc| {
        let statement = OwnerRemoved {
            principal,
            hlc,
            written_by,
        };
        let signed = Signed::sign(&signer, Some(workforce), statement)?;
        Ok(EventBody::OwnerRemoved(signed))
    })?;
    let message = format!(
        "{label} is no longer an owner, and stays a member; what they wrote as an owner and this \
         machine had not seen does not count"
    );
    done(json, message, &event, None)
}

/// The member that `@bob` or `bob` names, and their role.
fn named(state: &State, member: &str) -> anyhow::Result<(PrincipalKey, Role)> {
    let handle = member.strip_prefix('@').unwrap_or(member);
    let sharing = (state.members())
        .filter(|(_, member)| member.handle.as_str() == handle)
        .count();
    if sharing > 1 {
        bail!("{sharing} members are @{handle}: `wf members` says how to leave one out");
    }
    state
        .member_by_handle(handle)
        .and_then(|principal| Some((principal, state.role_of(&principal)?)))
        .with_context(|| format!("there is no member @{handle}; `wf members` lists them"))
}

fn unchanged(json: bool, message: String) -> anyhow::Result<()> {
    emit(
        json,
        &Done {
            message,
            event: None,
            session: None,
            item: None,
        },
        |done| format!("{}\n", done.message),
    )
}
