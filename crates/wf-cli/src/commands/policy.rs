//! `wf policy`: showing and changing the policy of the workforce.

use anyhow::Context;
use wf_core::event::{EventBody, PolicySet};
use wf_core::identity::Signed;
use wf_core::policy::{DEFAULT_POLICY_TOML, Policy};

use super::signed::author_signed;
use super::{done, edit_until_valid, emit};
use crate::cli::*;
use crate::workspace::Workspace;

pub(super) fn policy(
    json: bool,
    command: PolicyCommand,
    workspace: &mut Workspace,
) -> anyhow::Result<()> {
    let current = workspace
        .state()
        .policy()
        .expect("a workforce has a policy")
        .source
        .clone();
    if let Some(error) = workspace.state().unreadable_policy() {
        eprintln!(
            "this version of wf cannot read the policy set last ({}); this is the last one it could read",
            wf_core::error_chain(&error)
        );
    }
    match command {
        PolicyCommand::Show => emit(json, &current, |source| source.clone()),
        PolicyCommand::Preset { preset } => {
            emit(json, &self::preset(preset), |source| source.clone())
        }
        PolicyCommand::Apply { file } => {
            let source = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            apply_policy(json, workspace, source)
        }
        PolicyCommand::Edit => {
            let edited = edit_until_valid(&current, ".toml", |source| {
                Policy::parse(source)?;
                Ok(source.to_string())
            })?;
            if edited == current {
                return emit(json, &"policy unchanged", |message| format!("{message}\n"));
            }
            apply_policy(json, workspace, edited)
        }
    }
}

fn apply_policy(json: bool, workspace: &mut Workspace, source: String) -> anyhow::Result<()> {
    Policy::parse(&source)?;
    let principal = workspace.principal_signer()?;
    let event = author_signed(workspace, |workforce, hlc| {
        Ok(EventBody::PolicySet(Signed::sign(
            &principal,
            Some(workforce),
            PolicySet {
                policy: source.clone(),
                hlc,
            },
        )?))
    })?;
    done(json, "policy replaced".to_string(), &event, None)
}

/// The policy of `preset`: the default policy with the review level of tasks the preset gives
/// them, after comments that say what else the preset needs.
pub(super) fn preset(preset: PolicyPreset) -> String {
    let (comments, review) = match preset {
        PolicyPreset::Barebones => (
            "# Barebones: nothing is reviewed. A task's work is merged when its agent submits it.\n\
             # Agents run without Fence and are allowed what they ask, for a machine that is a\n\
             # sandbox itself, such as a container. Set this in the machine config\n\
             # (~/.config/workforce/config.toml) of each machine that runs agents:\n\
             #\n\
             #     [sandbox]\n\
             #     kind = \"external\"\n\
             #\n\
             # With `kind = \"off\"` instead, agents run with your privileges, and what they ask\n\
             # goes through the deciders of the machine config, then to you.\n",
            "none",
        ),
        PolicyPreset::Simple => (
            "# Simple: you review every task before its work is merged.\n\
             # Agents run in Fence, the machine config's default sandbox.\n",
            "manual",
        ),
        PolicyPreset::Automated => (
            "# Automated: an agent reviews every task, and approved work is merged without you.\n\
             # The `standard` review level needs an agent with the capabilities `review` and\n\
             # `strong-model`, such as:\n\
             #\n\
             #     wf agent add reviewer --harness claude-code --capability review \\\n\
             #         --capability strong-model --start auto\n\
             #\n\
             # `wf item add --review manual` still has you review one item.\n\
             # Agents run in Fence, the machine config's default sandbox.\n",
            "standard",
        ),
    };
    let policy =
        DEFAULT_POLICY_TOML.replace("review = \"manual\"\n", &format!("review = \"{review}\"\n"));
    format!("{comments}\n{policy}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_preset_is_a_valid_policy_with_its_review_level_for_tasks() {
        for (preset, review) in [
            (PolicyPreset::Barebones, "none"),
            (PolicyPreset::Simple, "manual"),
            (PolicyPreset::Automated, "standard"),
        ] {
            let policy = Policy::parse(&super::preset(preset)).unwrap();
            let task = policy
                .types
                .iter()
                .find(|(name, _)| name.to_string() == "task")
                .map(|(_, task)| task)
                .unwrap();
            assert_eq!(
                task.review.as_ref().map(ToString::to_string).as_deref(),
                Some(review),
                "{preset:?}"
            );
        }
    }
}
