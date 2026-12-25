//! `wf check`: the checks of the policy, run on the checkout here as the merge runs them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Serialize;
use wf_core::name::CommandName;
use wf_core::policy::CheckConfig;
use wf_daemon::DataDir;
use wf_daemon::command::{Access, CommandRun, Confinement, Outcome};
use wf_daemon::machine_config::{MachineConfig, SandboxConfig};
use wf_daemon::sandbox::{ProbeOn, Sandbox, SandboxFault, probe};

use super::emit;
use crate::render;
use crate::report::advised;
use crate::theme;
use crate::workspace::Workspace;

#[derive(Serialize)]
struct CheckView {
    name: String,
    command: Vec<String>,
    #[serde(flatten)]
    result: CheckResult,
}

/// What came of a check; what did not pass keeps the end of its output and a log of all of it.
#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum CheckResult {
    Passed,
    Failed {
        /// Such as `exit status: 101`.
        status: String,
        tail: String,
        log: String,
    },
    TimedOut {
        /// How long it ran before it was stopped, such as `20m`.
        timeout: String,
        tail: String,
        log: String,
    },
}

impl CheckView {
    fn new(check: &CheckConfig, timeout: Duration, run: CommandRun) -> Self {
        let (tail, log) = (run.tail, run.log.display().to_string());
        let result = match run.outcome {
            Outcome::Passed => CheckResult::Passed,
            Outcome::Failed(status) => CheckResult::Failed {
                status: status.to_string(),
                tail,
                log,
            },
            Outcome::TimedOut => CheckResult::TimedOut {
                timeout: humantime::format_duration(timeout).to_string(),
                tail,
                log,
            },
        };
        Self {
            name: check.name.to_string(),
            command: check.run.clone(),
            result,
        }
    }

    fn passed(&self) -> bool {
        match self.result {
            CheckResult::Passed => true,
            CheckResult::Failed { .. } | CheckResult::TimedOut { .. } => false,
        }
    }
}

/// Runs the checks of the policy named in `names`, or all of them, one after another in the
/// checkout that contains `cwd`. Fails when one does not pass.
pub(super) fn check(
    json: bool,
    workspace: &Workspace,
    cwd: &Path,
    names: Vec<CommandName>,
) -> anyhow::Result<()> {
    let policy = &workspace
        .state()
        .policy()
        .expect("a workforce has a policy")
        .policy;
    let checks = chosen(&policy.merge.checks, &names)?;
    if checks.is_empty() {
        return emit(json, &Vec::<CheckView>::new(), |_| {
            "the policy has no checks: `[[merge.check]]`\n".to_string()
        });
    }
    let directory = wf_vcs::GitCli::checkout_root(cwd)?;
    // The logs of failed checks stay for reading; the rest goes with the directory.
    let scratch = tempfile::Builder::new().prefix("wf-check-").tempdir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let machine = runtime.block_on(Machine::here(workspace, &directory))?;
    let confinement = machine.confinement();

    let mut views = Vec::new();
    for check in checks {
        let timeout = machine.timeout(check);
        let log = scratch
            .path()
            .join("logs")
            .join(format!("{}.log", check.name));
        let run = runtime.block_on(confinement.run(&check.name, &check.run, timeout, &log))?;
        let view = CheckView::new(check, timeout, run);
        if !json {
            anstream::print!("{}", render(&view));
        }
        views.push(view);
    }

    let failed: Vec<&str> = views
        .iter()
        .filter(|view| !view.passed())
        .map(|view| view.name.as_str())
        .collect();
    if json {
        emit(json, &views, |_| String::new())?;
    }
    if failed.is_empty() {
        return Ok(());
    }
    let _ = scratch.keep();
    bail!(
        "{} of {} checks did not pass: {}",
        failed.len(),
        views.len(),
        failed.join(", ")
    )
}

/// The checks of the policy that `names` names, in the policy's order; all of them without
/// names.
fn chosen<'a>(
    checks: &'a [CheckConfig],
    names: &[CommandName],
) -> anyhow::Result<Vec<&'a CheckConfig>> {
    if let Some(unknown) = names
        .iter()
        .find(|name| !checks.iter().any(|check| &check.name == *name))
    {
        let known: Vec<String> = checks.iter().map(|check| check.name.to_string()).collect();
        match known.as_slice() {
            [] => bail!("the policy has no checks, and so no check `{unknown}`"),
            _ => bail!(
                "the policy has no check `{unknown}`; it has {}",
                known.join(", ")
            ),
        }
    }
    Ok(checks
        .iter()
        .filter(|check| names.is_empty() || names.contains(&check.name))
        .collect())
}

/// How the checks run on this machine.
enum Machine<'a> {
    /// In a session, in the sandbox and environment of its agent already. The machine config is
    /// out of its reach, so the policy's timeouts apply as they are.
    Session { directory: &'a Path },
    /// Outside a session: in the sandbox the machine config gives checks, with the environment
    /// of agents, as the daemon runs them before a merge.
    Agents {
        directory: &'a Path,
        /// Where git keeps the objects of the checkout, outside of it in a linked worktree.
        git_directory: PathBuf,
        socket: PathBuf,
        data_dir: DataDir,
        config_path: PathBuf,
        config: Box<MachineConfig>,
        sandbox: Box<Sandbox>,
        /// Where the profile of nono is written.
        profile_file: PathBuf,
        /// Where the git config the checks run with is written.
        git_config: PathBuf,
        /// Holds both: where agents cannot write, as they could change them.
        _sandbox_files: tempfile::TempDir,
    },
}

impl<'a> Machine<'a> {
    async fn here(workspace: &Workspace, directory: &'a Path) -> anyhow::Result<Self> {
        if workspace.session().is_some() {
            return Ok(Machine::Session { directory });
        }
        let config_path = MachineConfig::path_from_env().context("HOME is not set")?;
        let config = Box::new(MachineConfig::load(&config_path)?);
        let socket = workspace.data.daemon_socket();
        let fault = |fault: SandboxFault| advised(fault.to_string(), fault.remedy());
        let sandbox = match &config.sandbox {
            None => return Err(fault(SandboxFault::NotSetUp)),
            Some(SandboxConfig::Off) => Sandbox::Off,
            Some(SandboxConfig::External) => Sandbox::External,
            Some(SandboxConfig::Nono(sandbox)) => {
                let on = ProbeOn {
                    machine: &wf_nono::Machine::from_env().context("HOME is not set")?,
                    data_dir: &workspace.data,
                    socket: &socket,
                    machine_config: Some(&config_path),
                    environment: &config.environment,
                    harness: None,
                    wf: &std::env::current_exe().context("finding the wf binary")?,
                    internet: false,
                };
                let profile = sandbox.profile_of(&workspace.workforce());
                let probed = probe(sandbox.nono, &profile, on).await.map_err(fault)?;
                Sandbox::Nono(Box::new(probed.nono))
            }
        };
        let sandbox_directory = workspace
            .data
            .workforce(&workspace.workforce())
            .join("sandbox");
        std::fs::create_dir_all(&sandbox_directory)
            .with_context(|| sandbox_directory.display().to_string())?;
        let sandbox_files = tempfile::Builder::new()
            .prefix("check-")
            .tempdir_in(&sandbox_directory)
            .with_context(|| sandbox_directory.display().to_string())?;
        Ok(Machine::Agents {
            directory,
            git_directory: wf_vcs::GitCli::open(directory)?
                .git_directory()
                .to_path_buf(),
            socket,
            data_dir: workspace.data.clone(),
            config_path,
            config,
            sandbox: Box::new(sandbox),
            profile_file: sandbox_files.path().join("check.json"),
            git_config: sandbox_files.path().join("check.gitconfig"),
            _sandbox_files: sandbox_files,
        })
    }

    fn confinement(&self) -> Confinement<'_> {
        match self {
            Machine::Session { directory } => Confinement::Session { directory },
            Machine::Agents {
                directory,
                git_directory,
                socket,
                data_dir,
                config_path,
                config,
                sandbox,
                profile_file,
                git_config,
                _sandbox_files: _,
            } => Confinement::for_checks(
                Access {
                    directory,
                    git_directory: Some(git_directory),
                    read: Vec::new(),
                    socket,
                    approval_socket: None,
                    data_dir,
                    machine_config: Some(config_path),
                    harness: None,
                },
                sandbox,
                &config.environment,
                profile_file,
                git_config,
            ),
        }
    }

    fn timeout(&self, check: &CheckConfig) -> Duration {
        match self {
            Machine::Session { .. } => check.timeout,
            Machine::Agents { config, .. } => config.check.timeout(check),
        }
    }
}

/// `✓ fmt`, or `✗ clippy` with why, the end of its output and where the rest is.
fn render(view: &CheckView) -> String {
    let (why, tail, log) = match &view.result {
        CheckResult::Passed => {
            return format!("{} {}\n", render::paint(theme::success(), "✓"), view.name);
        }
        CheckResult::Failed { status, tail, log } => (status.clone(), tail, log),
        CheckResult::TimedOut { timeout, tail, log } => {
            (format!("stopped after {timeout}"), tail, log)
        }
    };
    let dimmed = |text: String| render::paint(theme::text_dimmed(), text);
    format!(
        "{} {}  {}\n  {}\n\n{tail}\n\n  {}\n",
        render::paint(theme::error(), "✗"),
        view.name,
        dimmed(why),
        render::paint(theme::code(), view.command.join(" ")),
        dimmed(format!("log: {log}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str) -> CheckConfig {
        CheckConfig {
            name: CommandName::new(name).unwrap(),
            run: vec!["true".to_string()],
            timeout: Duration::from_secs(60),
        }
    }

    fn names(names: &[&str]) -> Vec<CommandName> {
        names
            .iter()
            .map(|name| CommandName::new(*name).unwrap())
            .collect()
    }

    #[test]
    fn named_checks_run_in_the_policys_order_and_all_without_names() {
        let checks = [check("fmt"), check("clippy"), check("test")];
        let chosen_names = |given: &[&str]| -> Vec<String> {
            chosen(&checks, &names(given))
                .unwrap()
                .iter()
                .map(|check| check.name.to_string())
                .collect()
        };
        assert_eq!(chosen_names(&[]), ["fmt", "clippy", "test"]);
        assert_eq!(chosen_names(&["test", "fmt"]), ["fmt", "test"]);
    }

    #[test]
    fn a_name_the_policy_does_not_have_is_refused_with_those_it_has() {
        let checks = [check("fmt"), check("clippy")];
        let error = chosen(&checks, &names(&["fmt", "lint"])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the policy has no check `lint`; it has fmt, clippy"
        );
    }
}
