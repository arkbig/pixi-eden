use clap::{Args, CommandFactory, Parser, Subcommand};
use eden_core::{AppError, AppResult, report_error};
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
    /// Override the local home recorded during initialization.
    #[arg(long, value_name = "PATH", hide = true)]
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
    /// Override the local home containing initialization state.
    #[arg(long, value_name = "PATH", hide = true)]
    local_home: Option<PathBuf>,
}

fn run() -> AppResult {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::Init(args)) => {
            println!("{}", home::init_from_environment(&args.local_home)?);
            Ok(())
        }
        Some(Command::Apply(args)) => {
            println!(
                "{}",
                home::apply_from_environment(
                    args.local_home.as_deref(),
                    args.result_file.as_deref(),
                    args.force,
                    args.dry_run,
                )?
            );
            Ok(())
        }
        Some(Command::Status(args)) => {
            println!(
                "{}",
                home::status_from_environment(args.local_home.as_deref())?
            );
            Ok(())
        }
        Some(Command::Version) => {
            println!("eden-home {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(Command::Help) | None => Cli::command().print_help().map_err(|error| {
            AppError::new(
                eden_core::ErrorKind::System,
                format!("could not print help: {error}"),
            )
        }),
    }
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
