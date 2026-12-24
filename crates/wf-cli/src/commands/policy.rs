//! `wf policy`: showing and changing the policy of the workforce.

use anyhow::Context;
use wf_core::event::{EventBody, PolicySet};
use wf_core::identity::Signed;
use wf_core::policy::{AttributionConfig, DEFAULT_POLICY_TOML, Policy};
use wf_daemon::SessionError;
use wf_daemon::machine_config::{MachineConfig, MergeSigningConfig};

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
                Policy::parse_to_set(source)?;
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
    let policy = Policy::parse_to_set(&source)?;
    refuse_device_signatures_for_principal(&policy)?;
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

/// Fails when this machine signs merges with its device key, which names wf in the history, and
/// `policy` has the history name only the principal. Another machine that does says so when it
/// would merge.
pub(super) fn refuse_device_signatures_for_principal(policy: &Policy) -> anyhow::Result<()> {
    let names_only_principal = policy.commits.attribution == AttributionConfig::Principal;
    // One that cannot be read is a fault of the machine, which the inbox lists.
    let signing = MachineConfig::path_from_env()
        .filter(|_| names_only_principal)
        .and_then(|path| MachineConfig::load(&path).ok())
        .map(|config| config.commits.merge_signing);
    match signing {
        Some(MergeSigningConfig::Device) => Err(SessionError::DeviceSignsForPrincipal.into()),
        Some(MergeSigningConfig::AsConfigured | MergeSigningConfig::Unsigned) | None => Ok(()),
    }
}

/// The policy of `preset`: the default policy with the review level of tasks the preset gives
/// them, after comments that say what else the preset needs.
pub(super) fn preset(preset: PolicyPreset) -> String {
    let (comments, review) = match preset {
        PolicyPreset::Barebones => (
            "# Barebones: nothing is reviewed. A task's work is merged when its agent submits it.\n\
             # Agents run without a sandbox command and are allowed what they ask, for a machine that is a\n\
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
             # Agents run in the sandbox of each machine, which `wf sandbox init` sets up.\n",
            "manual",
        ),
        PolicyPreset::Automated => (
            "# Automated: an agent reviews every task, and approved work is merged without you.\n\
             # The `standard` review level needs an agent with the capabilities `review` and\n\
             # `strong-model`, such as:\n\
             #\n\
             #     wf agent add reviewer --harness claude-code --role review \\\n\
             #         --capability review --capability strong-model --start auto\n\
             #\n\
             # `wf task add --review manual` still has you review one item.\n\
             # Agents run in the sandbox of each machine, which `wf sandbox init` sets up.\n",
            "standard",
        ),
    };
    let policy =
        DEFAULT_POLICY_TOML.replace("review = \"manual\"\n", &format!("review = \"{review}\"\n"));
    format!("{comments}\n{policy}")
}

/// The policy `wf init --without-trace` founds a workforce with: the default policy, with nothing
/// in the history that names wf, a task or an agent.
pub(super) fn without_trace() -> String {
    DEFAULT_POLICY_TOML.replace(
        "[merge]\n",
        "# What others see of the repository names neither wf nor its tasks and agents.\n\
         [commits]\n\
         attribution = \"principal\"\n\n\
         [merge]\n\
         landing = \"commits\"\n\
         task_reference = \"omitted\"\n",
    )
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
            let policy = Policy::parse_to_set(&super::preset(preset)).unwrap();
            assert_eq!(policy.tasks.review.to_string(), review, "{preset:?}");
        }
    }
}
