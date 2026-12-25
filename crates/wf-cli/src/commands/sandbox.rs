//! `wf sandbox`: sets up the sandbox of agents and checks, and tries it out.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Serialize;
use toml_edit::{DocumentMut, Item, Table, value};
use wf_daemon::DataDir;
use wf_daemon::machine_config::{MachineConfig, SandboxConfig};
use wf_daemon::sandbox::{Attempt, ProbeOn, SandboxFault, probe};
use wf_harness::KnownHarness;
use wf_nono::ChosenProfile;

use super::emit;
use crate::cli::SandboxCommand;
use crate::report::advised;

pub(super) fn sandbox(json: bool, command: SandboxCommand, data: &DataDir) -> anyhow::Result<()> {
    let config_path = MachineConfig::path_from_env().context("HOME is not set")?;
    match command {
        SandboxCommand::Init => init(json, &config_path, data),
        SandboxCommand::Check => check(json, &config_path, data),
        SandboxCommand::ProbeInside(_) => unreachable!("`main` runs it before anything else"),
    }
}

#[derive(Serialize)]
struct InitView {
    config: String,
    /// What `[sandbox]` said before, when it said something else.
    replaced: Option<String>,
}

fn init(json: bool, config_path: &Path, data: &DataDir) -> anyhow::Result<()> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| config_path.display().to_string()),
    };
    let edited = with_nono(&text).with_context(|| config_path.display().to_string())?;
    if edited.text != text {
        let written = || {
            std::fs::create_dir_all(config_path.parent().unwrap_or(Path::new(".")))?;
            // In place, not through a rename, as the config may be a symlink.
            std::fs::write(config_path, &edited.text)
        };
        written().with_context(|| format!("writing {}", config_path.display()))?;
    }
    let view = InitView {
        config: config_path.display().to_string(),
        replaced: edited.replaced,
    };
    if !json {
        emit(json, &view, |view| {
            let replaced = match &view.replaced {
                Some(before) => format!(", in place of:\n\n{}\n", indented(before)),
                None => String::new(),
            };
            format!(
                "`[sandbox]` in {} runs agents and checks in nono{replaced}\n",
                view.config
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

struct Edited {
    text: String,
    replaced: Option<String>,
}

/// The config `text` with nono as the sandbox, and everything else as it is.
fn with_nono(text: &str) -> anyhow::Result<Edited> {
    let mut document: DocumentMut = text.parse()?;
    let is_set = document
        .get("sandbox")
        .and_then(Item::as_table_like)
        .and_then(|table| table.get("kind"))
        .and_then(Item::as_str)
        == Some("nono");
    if is_set {
        return Ok(Edited {
            text: text.to_string(),
            replaced: None,
        });
    }
    let before = document.get("sandbox").map(|sandbox| match sandbox {
        Item::Table(table) => format!("[sandbox]\n{table}"),
        Item::None | Item::Value(_) | Item::ArrayOfTables(_) => format!("sandbox = {sandbox}"),
    });
    match document.get_mut("sandbox") {
        // The comments above it and its place in the file stay.
        Some(Item::Table(table)) => {
            table.clear();
            table.insert("kind", value("nono"));
        }
        Some(_) | None => {
            document.remove("sandbox");
            let mut table = Table::new();
            table.insert("kind", value("nono"));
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
    /// The version of nono.
    nono: String,
    /// The profile of the principal's that was tried out; none for what wf itself allows.
    profile: Option<ProfileView>,
    /// Whether it reached the daemon; not when none runs, which is no fault of the sandbox.
    reached_daemon: bool,
    /// Whether a connection past any proxy gets out.
    direct_connection: bool,
    /// What to know although it works.
    notes: Vec<String>,
}

#[derive(Serialize)]
struct ProfileView {
    name: String,
    /// The key of the machine config that names it.
    named_by: String,
}

fn check(json: bool, config_path: &Path, data: &DataDir) -> anyhow::Result<()> {
    let checked = try_out(config_path, data)?;
    emit(json, &checked, |checked| {
        checked.iter().map(render_checked).collect()
    })
}

fn render_checked(checked: &CheckedView) -> String {
    let profile = match &checked.profile {
        Some(profile) => format!(
            " with the profile `{}` of `{}`",
            profile.name, profile.named_by
        ),
        None => String::new(),
    };
    let daemon = match checked.reached_daemon {
        true => ", reaches the daemon",
        false => " (no daemon runs, so reaching it was not tried)",
    };
    let direct = match checked.direct_connection {
        true => "a connection past any proxy gets out, so an agent can send what it reads anywhere",
        false => "no connection past any proxy got out",
    };
    let notes: String = checked
        .notes
        .iter()
        .map(|note| format!("note: {note}\n"))
        .collect();
    format!(
        "nono {} works{profile}: an agent writes in its directory{daemon}, reads no keys of wf's \
         and writes nothing next to it; {direct}\n{notes}",
        checked.nono
    )
}

/// Runs the probe in nono with every profile the machine config names.
fn try_out(config_path: &Path, data: &DataDir) -> anyhow::Result<Vec<CheckedView>> {
    let config = MachineConfig::load(config_path)?;
    let advise = |fault: SandboxFault| advised(fault.to_string(), fault.remedy());
    let sandbox = match &config.sandbox {
        None => return Err(advise(SandboxFault::NotSetUp)),
        Some(SandboxConfig::Nono(sandbox)) => sandbox,
        Some(SandboxConfig::Off | SandboxConfig::External) => {
            bail!("agents run without nono on this machine, as `[sandbox]` says")
        }
    };
    let mut tried: Vec<_> = sandbox
        .profiles()
        .into_iter()
        .map(|profile| (profile, config.environment.clone()))
        .collect();
    tried.extend(config.agents.keys().filter_map(|agent| {
        let profile = config.profile_of(agent)?;
        Some((profile, config.environment_of(agent)))
    }));
    let machine = wf_nono::Machine::from_env().context("HOME is not set")?;
    let wf: PathBuf = std::env::current_exe().context("finding the wf binary")?;
    let socket = data.daemon_socket();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut checked = Vec::new();
    for (profile, environment) in tried {
        let on = ProbeOn {
            machine: &machine,
            data_dir: data,
            socket: &socket,
            machine_config: Some(config_path),
            environment: &environment,
            // Any of them: what it takes to write its directory is the same.
            harness: Some(KnownHarness::ClaudeCode),
            wf: &wf,
            internet: true,
        };
        let probed = runtime
            .block_on(probe(sandbox.nono, &profile, on))
            .map_err(advise)?;
        checked.push(CheckedView {
            nono: probed.version.to_string(),
            profile: match profile {
                ChosenProfile::Default => None,
                ChosenProfile::Named { name, by } => Some(ProfileView {
                    name: name.to_string(),
                    named_by: by,
                }),
            },
            reached_daemon: probed.reached_daemon,
            direct_connection: matches!(probed.direct_connection, Some(Attempt::Worked)),
            notes: probed.notes,
        });
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_runs_nono_and_keeps_everything_else() {
        let edited = |text: &str| with_nono(text).unwrap();
        assert_eq!(edited("").text, "[sandbox]\nkind = \"nono\"\n");

        let text = "# mine\n[sandbox] # why\ncommand = [\"~/s\"]\n\n[storage]\nbudget = \"30GB\" # small\n";
        let replaced = edited(text);
        assert_eq!(
            replaced.text,
            "# mine\n[sandbox] # why\nkind = \"nono\"\n\n[storage]\nbudget = \"30GB\" # small\n"
        );
        assert!(replaced.replaced.unwrap().contains("command = [\"~/s\"]"));

        let added = edited("[storage]\nbudget = \"30GB\"\n");
        assert_eq!(
            added.text,
            "[storage]\nbudget = \"30GB\"\n\n[sandbox]\nkind = \"nono\"\n"
        );
        let own = format!("{}gpu = true\n", added.text);
        let again = edited(&own);
        assert_eq!(again.text, own);
        assert_eq!(again.replaced, None);
    }
}
