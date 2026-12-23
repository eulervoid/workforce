use wf_cli::cli::{Command, SandboxCommand};
use wf_cli::report::Report;
use wf_daemon::DataDir;
use wf_daemon::sandbox::InsideProbe;

fn main() -> std::process::ExitCode {
    let cli = wf_cli::cli::parse();
    // Runs inside `git fetch`, whose stderr is the daemon's log: no theme, config or data needed.
    if matches!(cli.command, Some(Command::GitBridge)) {
        if let Err(error) = wf_daemon::run_git_bridge() {
            eprintln!("error: {}", wf_daemon::explain(&error));
            return std::process::ExitCode::FAILURE;
        }
        return std::process::ExitCode::SUCCESS;
    }
    // Runs in a sandbox, which keeps the config and data from it.
    if let Some(Command::Sandbox(SandboxCommand::ProbeInside(args))) = cli.command {
        return InsideProbe::from(args).run();
    }
    wf_cli::theme::load();
    let result = (|| {
        let data = DataDir::from_env()?;
        let cwd = std::env::current_dir()?;
        wf_cli::commands::run(cli, data, &cwd)
    })();
    if let Err(error) = result {
        eprintln!("error: {}", Report::of(&error).text());
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
