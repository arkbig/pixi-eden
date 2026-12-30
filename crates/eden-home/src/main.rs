use clap::{Args, CommandFactory, Parser, Subcommand};
use eden_core::{AppResult, print_stdout, printed, report_error};
use std::path::PathBuf;
use std::process::ExitCode;

mod chezmoi;
mod home;

const PROGRAM: &str = "eden-home";

#[derive(Debug, Parser)]
#[command(
    name = "eden-home",
    version,
    disable_help_subcommand = true,
    about = "Manage a machine-local home from an account-home source directory"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize the local home and seed the account-home source directory.
    Init(InitArgs),
    /// Apply account-home sources to the initialized local home.
    Apply(ApplyArgs),
    /// Show a read-only status report.
    Status(StatusArgs),
    /// Print the CLI version.
    Version,
    /// Show help.
    Help,
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Absolute path to the machine-local home.
    #[arg(long, value_name = "PATH")]
    local_home: PathBuf,
}

#[derive(Debug, Args)]
struct ApplyArgs {
    /// Initialized machine-local home, HOME by default.
    #[arg(long, value_name = "PATH")]
    local_home: Option<PathBuf>,
    /// Atomically record the structured apply result for pixi-eden integration.
    #[arg(long, value_name = "PATH", hide = true)]
    result_file: Option<PathBuf>,
    /// Replace files that conflict with managed state.
    #[arg(long)]
    force: bool,
    /// Preview the operation without applying files.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct StatusArgs {
    /// Initialized machine-local home, HOME by default.
    #[arg(long, value_name = "PATH")]
    local_home: Option<PathBuf>,
}

fn run() -> AppResult {
    let cli = Cli::parse();

    let message = match cli.command {
        Some(Command::Init(args)) => home::init_from_environment(&args.local_home)?,
        Some(Command::Apply(args)) => home::apply_from_environment(
            args.local_home.as_deref(),
            args.result_file.as_deref(),
            args.force,
            args.dry_run,
        )?,
        Some(Command::Status(args)) => home::status_from_environment(args.local_home.as_deref())?,
        Some(Command::Version) => format!("eden-home {}", env!("CARGO_PKG_VERSION")),
        Some(Command::Help) | None => return printed(Cli::command().print_help()),
    };
    print_stdout(format!("{message}\n").as_bytes())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_error(PROGRAM, &error);
            ExitCode::from(error.exit_code() as u8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_generates_public_help() {
        let help = Cli::command().render_help().to_string();

        for command in ["init", "apply", "status", "version", "help"] {
            assert!(help.contains(command), "missing command {command}");
        }
    }

    #[test]
    fn rejects_unknown_option_as_usage_error() {
        let error = Cli::try_parse_from(["eden-home", "status", "--unknown"]).unwrap_err();

        assert_eq!(error.exit_code(), eden_core::EXIT_USAGE);
    }
}
