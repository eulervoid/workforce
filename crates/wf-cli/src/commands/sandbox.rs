//! `wf sandbox`: sets up the command agents and checks are confined with, and tries it out.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Serialize;
use toml_edit::{Array, DocumentMut, Item, Table, value};
use wf_core::id::{HashId, WorkforceId};
use wf_core::remedy::Remedy;
use wf_daemon::DataDir;
use wf_daemon::machine_config::{MachineConfig, SandboxConfig};
use wf_daemon::sandbox::{Attempt, ProbeOn, SandboxFault, SandboxPreset, probe, template_path};
use wf_harness::KnownHarness;

use super::emit;
use crate::cli::SandboxCommand;
use crate::report::advised;

pub(super) fn sandbox(json: bool, command: SandboxCommand, data: &DataDir) -> anyhow::Result<()> {
    let config_path = MachineConfig::path_from_env().context("HOME is not set")?;
    match command {
        SandboxCommand::Init { preset, force } => init(json, preset, force, &config_path, data),
        SandboxCommand::Check => check(json, &config_path, data),
        SandboxCommand::ProbeInside(_) => unreachable!("`main` runs it before anything else"),
    }
}

#[derive(Serialize)]
struct InitView {
    preset: &'static str,
    script: String,
    config: String,
    /// What `[sandbox]` said before, when it said something else.
    replaced: Option<String>,
}

fn init(
    json: bool,
    preset: SandboxPreset,
    force: bool,
    config_path: &Path,
    data: &DataDir,
) -> anyhow::Result<()> {
    let script = template_path(config_path);
    // Read first, so that nothing is written when the config cannot be edited.
    let text = match std::fs::read_to_string(config_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| config_path.display().to_string()),
    };
    let edited = with_sandbox(&text, &below_home(&script))
        .with_context(|| config_path.display().to_string())?;
    write_script(&script, preset, force)?;
    if edited.text != text {
        // In place, not through a rename, as the config may be a symlink.
        std::fs::write(config_path, &edited.text)
            .with_context(|| format!("writing {}", config_path.display()))?;
    }
    let view = InitView {
        preset: preset.name(),
        script: script.display().to_string(),
        config: config_path.display().to_string(),
        replaced: edited.replaced,
    };
    if !json {
        emit(json, &view, |view| {
            let replaced = match &view.replaced {
                Some(before) => format!(", in place of:\n\n{}\n", indented(before)),
                None => String::new(),
            };
            let logins = match preset {
                SandboxPreset::NonoLoginProxy => {
                    "agents see a placeholder of the logins the script lists, and nono puts in the \
                     real value"
                }
                SandboxPreset::Nono => {
                    "agents see the real value of the logins you pass on to them"
                }
            };
            format!(
                "wrote {}, which is yours to edit\n{logins}\n`[sandbox]` in {} runs agents \
                 and checks in it{replaced}\n",
                view.script, view.config
            )
        })?;
        return check(json, config_path, data);
    }
    // One document, so what the probe says is only told when it fails.
    try_out(config_path, data)?;
    emit(json, &view, |_| String::new())
}

fn indented(text: &str) -> String {
    text.trim()
        .lines()
        .map(|line| format!("    {line}\n"))
        .collect()
}

/// `path` as the principal writes it, with `~` for the home directory.
fn below_home(path: &Path) -> String {
    std::env::var_os("HOME")
        .and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(
            || path.display().to_string(),
            |path| format!("~/{}", path.display()),
        )
}

/// Writes the script, unless another one is there that `force` does not give up.
fn write_script(path: &Path, preset: SandboxPreset, force: bool) -> anyhow::Result<()> {
    let script = preset.script();
    match std::fs::read(path) {
        Ok(there) if there == script.as_bytes() || force => {}
        Ok(_) => {
            return Err(advised(
                format!(
                    "{} is there already and differs from the preset `{}`",
                    path.display(),
                    preset.name()
                ),
                Remedy::new(
                    "keep it, or replace it and your edits with `--force`; `login_proxy` in it is \
                     all the presets differ in",
                ),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| path.display().to_string()),
    }
    let written = || {
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o755)
            .open(path)?
            .write_all(script.as_bytes())?;
        // Also when it was there without the right to run it.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    };
    written().with_context(|| format!("writing {}", path.display()))
}

struct Edited {
    text: String,
    replaced: Option<String>,
}

/// The config `text` with `[sandbox] command` naming `script`, and everything else as it is.
fn with_sandbox(text: &str, script: &str) -> anyhow::Result<Edited> {
    let mut document: DocumentMut = text.parse()?;
    let before = document.get("sandbox").map(|sandbox| match sandbox {
        Item::Table(table) => format!("[sandbox]\n{table}"),
        Item::None | Item::Value(_) | Item::ArrayOfTables(_) => format!("sandbox = {sandbox}"),
    });
    let command: Array = [script].into_iter().collect();
    let is_set = document
        .get("sandbox")
        .and_then(Item::as_table_like)
        .is_some_and(|table| {
            table.len() == 1
                && table
                    .get("command")
                    .and_then(Item::as_array)
                    .is_some_and(|words| words.to_string().trim() == command.to_string())
        });
    if is_set {
        return Ok(Edited {
            text: text.to_string(),
            replaced: None,
        });
    }
    match document.get_mut("sandbox") {
        // The comments above it and its place in the file stay.
        Some(Item::Table(table)) => {
            table.clear();
            table.insert("command", value(command));
        }
        Some(_) | None => {
            document.remove("sandbox");
            let mut table = Table::new();
            table.insert("command", value(command));
            if !text.trim().is_empty() {
                table.decor_mut().set_prefix("\n");
            }
            document.insert("sandbox", Item::Table(table));
        }
    }
    Ok(Edited {
        text: document.to_string(),
        replaced: before,
    })
}

#[derive(Serialize)]
struct CheckedView {
    command: String,
    /// The workforce it was tried out for; none on a machine that has none.
    workforce: Option<WorkforceId>,
    /// Whether it reached the daemon; not when none runs, which is no fault of the sandbox.
    reached_daemon: bool,
    /// Whether a connection past any proxy gets out.
    direct_connection: bool,
    /// What the command said while it was tried out; empty when nothing.
    said: String,
}

fn check(json: bool, config_path: &Path, data: &DataDir) -> anyhow::Result<()> {
    let checked = try_out(config_path, data)?;
    emit(json, &checked, |checked| {
        checked
            .iter()
            .map(|checked| {
                let daemon = match checked.reached_daemon {
                    true => ", reaches the daemon",
                    false => " (no daemon runs, so reaching it was not tried)",
                };
                let direct = match checked.direct_connection {
                    true => {
                        "a connection past any proxy gets out, so an agent can send what it reads \
                         anywhere"
                    }
                    false => "no connection past any proxy got out",
                };
                let said = match checked.said.as_str() {
                    "" => String::new(),
                    said => format!("\n{said}\n"),
                };
                let workforce = match checked.workforce {
                    Some(workforce) => format!(" for workforce {}", workforce.short()),
                    None => String::new(),
                };
                format!(
                    "`{}` works{workforce}: an agent writes in its directory{daemon}, reads no keys of wf's \
                     and writes nothing next to it; {direct}\n{said}",
                    checked.command
                )
            })
            .collect()
    })
}

/// Runs the probe through every sandbox command of the machine config.
fn try_out(config_path: &Path, data: &DataDir) -> anyhow::Result<Vec<CheckedView>> {
    let config = MachineConfig::load(config_path)?;
    let every = config.sandbox.as_ref().ok_or(SandboxFault::NotSetUp);
    let every = every.map_err(|fault| advised(fault.to_string(), fault.remedy()))?;
    let own = config.agents.iter().filter_map(|(agent, own)| {
        let command = own.sandbox.clone()?;
        Some((command, config.environment_of(agent)))
    });
    let mut commands = Vec::new();
    match every {
        SandboxConfig::Command(command) => {
            commands.push((command.clone(), config.environment.clone()));
        }
        SandboxConfig::Off | SandboxConfig::External => {}
    }
    commands.extend(own);
    if commands.is_empty() {
        bail!("agents run without a sandbox command on this machine");
    }
    let wf: PathBuf = std::env::current_exe().context("finding the wf binary")?;
    let socket = data.daemon_socket();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut checked = Vec::new();
    // A command may let each workforce reach something else.
    let workforces = match data.workforce_ids() {
        ids if ids.is_empty() => vec![None],
        ids => ids.into_iter().map(Some).collect(),
    };
    let each = commands
        .iter()
        .flat_map(|tried| workforces.iter().map(move |workforce| (tried, *workforce)));
    for ((command, environment), workforce) in each {
        let on = ProbeOn {
            workforce,
            data_dir: data,
            socket: &socket,
            machine_config: Some(config_path),
            environment,
            // Any of them: what it takes to write its directory is the same.
            harness: Some(KnownHarness::ClaudeCode),
            wf: &wf,
            internet: true,
        };
        let probed = runtime
            .block_on(probe(command, on))
            .map_err(|fault| advised(fault.to_string(), fault.remedy()))?;
        checked.push(CheckedView {
            command: probed.command.to_string(),
            workforce,
            reached_daemon: probed.reached_daemon,
            direct_connection: matches!(probed.direct_connection, Some(Attempt::Worked)),
            said: probed.said,
        });
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_names_the_script_and_keeps_everything_else() {
        let edited = |text: &str| with_sandbox(text, "~/s").unwrap();
        assert_eq!(edited("").text, "[sandbox]\ncommand = [\"~/s\"]\n");

        let text = "# mine\n[sandbox] # why\nkind = \"external\"\n\n[storage]\nbudget = \"30GB\" # small\n";
        let replaced = edited(text);
        assert_eq!(
            replaced.text,
            "# mine\n[sandbox] # why\ncommand = [\"~/s\"]\n\n[storage]\nbudget = \"30GB\" # small\n"
        );
        assert!(replaced.replaced.unwrap().contains("kind = \"external\""));

        let added = edited("[storage]\nbudget = \"30GB\"\n");
        assert_eq!(
            added.text,
            "[storage]\nbudget = \"30GB\"\n\n[sandbox]\ncommand = [\"~/s\"]\n"
        );
        let again = edited(&added.text);
        assert_eq!(again.text, added.text);
        assert_eq!(again.replaced, None);
    }
}
