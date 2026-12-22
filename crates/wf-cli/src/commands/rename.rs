//! `wf rename`: an owner gives the workforce another name. Its id, and everything in it, stays.

use crate::report::advised;
use anyhow::bail;
use wf_core::event::{EventBody, WorkforceRenamed};
use wf_core::identity::{Role, Signed};
use wf_core::remedy::Remedy;

use super::signed::author_signed;
use super::{done, emit};
use crate::workspace::Workspace;

pub(super) fn rename(json: bool, name: &str, workspace: &mut Workspace) -> anyhow::Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("the workforce needs a name");
    }
    if workspace.session().is_some() {
        return Err(advised(
            "an agent session cannot rename the workforce",
            Remedy::run("ask its owner to run it", "wf rename"),
        ));
    }
    let role = workspace
        .state()
        .member(&workspace.principal())
        .map(|member| member.role);
    match role {
        Some(Role::Owner) => {}
        Some(Role::Member) | None => {
            bail!("only an owner renames the workforce, and you are not one")
        }
    }
    if workspace.state().name() == Some(name) {
        return emit(
            json,
            &format!("the workforce is named \"{name}\" already"),
            |message| format!("{message}\n"),
        );
    }
    let principal = workspace.principal_signer()?;
    let event = author_signed(workspace, |workforce, hlc| {
        Ok(EventBody::WorkforceRenamed(Signed::sign(
            &principal,
            Some(workforce),
            WorkforceRenamed {
                name: name.to_string(),
                hlc,
            },
        )?))
    })?;
    done(
        json,
        format!("renamed the workforce to \"{name}\""),
        &event,
        None,
    )
}
