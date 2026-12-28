use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use eden_core::{AppError, AppResult, ErrorKind, report_error};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

const PROGRAM: &str = "pixi-eden";

mod child;
mod dependencies;
mod diagnostics;
mod docker_plugin;
mod expose;
#[cfg(test)]
mod fixture;
mod generate;
mod install;
mod nfs;
mod operation;
mod paths;
mod pixi_global;
mod runtime;
mod transaction;
mod uninstall;

#[derive(Debug, Parser)]
#[command(
    name = "pixi-eden",
    version,
    disable_help_subcommand = true,
    about = "Provision and enter the dedicated PixiEden runtime"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Install, update, or repair the dedicated runtime.
    Install(InstallArgs),
    /// Remove verified PixiEden-managed resources.
    Uninstall(UninstallArgs),
    /// Start an interactive Bash shell in the dedicated runtime.
    Shell,
    /// Run one command in the dedicated runtime.
    Run(RunArgs),
    /// Print shell activation code.
    Hook(HookArgs),
    /// Register the current shell as an active runtime parent.
    #[command(name = "hook-lease-acquire", hide = true)]
    HookLeaseAcquire(HookLeaseAcquireArgs),
    /// Generate a project integration.
    Generate(GenerateArgs),
    /// Expose a verified Pixi Global command.
    Expose(ExposeArgs),
    /// Remove an unchanged managed exposure.
    Unexpose(UnexposeArgs),
    /// Print CLI and release versions.
    Version,
    /// Remove unused shared NFS releases.
    Prune(PruneArgs),
    /// Show a read-only diagnostics report.
    Status,
    /// Show help.
    Help,
}

#[derive(Debug, Args)]
struct InstallArgs {
    /// Select local or NFS-shared account home mode.
    #[arg(long, value_enum, value_name = "MODE")]
    home_mode: Option<HomeModeArgument>,
    /// Machine-local home used in NFS mode.
    #[arg(long, value_name = "PATH")]
    local_home: Option<PathBuf>,
    /// Stable identity for the current machine.
    #[arg(long, value_name = "ID")]
    machine_id: Option<String>,
    /// Advanced override for the dedicated Pixi home.
    #[arg(long, value_name = "PATH")]
    pixi_home: Option<PathBuf>,
    /// Confirm lease recovery without asking.
    #[arg(long)]
    yes: bool,
    /// Update an existing installation, or replace all of its managed files.
    #[arg(long, value_enum, value_name = "MODE")]
    reinstall_mode: Option<ReinstallMode>,
    /// Recover one lease whose process ended on another host or container.
    #[arg(long, value_name = "LEASE_ID")]
    force_stale_lease: Option<String>,
    /// Confirm --reinstall-mode initialize without asking.
    #[arg(long)]
    confirm_initialize: bool,
}

#[derive(Debug, Args)]
struct UninstallArgs {
    /// Skip the destructive confirmation prompt.
    #[arg(long)]
    yes: bool,
    /// Recover one lease whose process ended on another host or container.
    #[arg(long, value_name = "LEASE_ID")]
    force_stale_lease: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum HomeModeArgument {
    Local,
    Nfs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReinstallMode {
    /// Update a verified installation to this version.
    Merge,
    /// Replace every managed file, including changed and missing ones.
    Initialize,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Command and arguments to execute without shell reinterpretation.
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    command: Vec<OsString>,
}

#[derive(Debug, Args)]
struct HookArgs {
    /// Shell that will evaluate the activation code.
    #[arg(value_enum)]
    shell: Shell,
}

#[derive(Debug, Args)]
struct HookLeaseAcquireArgs {
    #[arg(long, value_name = "PID")]
    pid: u32,
    #[arg(long, value_name = "LEASE_ID")]
    existing_lease_id: String,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Shell {
    Bash,
    Zsh,
}

#[derive(Debug, Args)]
struct GenerateArgs {
    /// Integration format to generate.
    #[arg(value_enum)]
    format: GenerateFormat,
    /// Replace existing output after creating a one-generation backup.
    #[arg(long)]
    force: bool,
    /// Print activation code for direnv evaluation instead of writing a file.
    #[arg(long)]
    print_envrc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum GenerateFormat {
    Direnv,
    Devcontainer,
    Dockerfile,
}

#[derive(Debug, Args)]
struct ExposeArgs {
    /// Exposed name of the Pixi Global command.
    command: String,
    /// Destination path for the exposure.
    #[arg(long, value_name = "PATH")]
    to: Option<PathBuf>,
    /// Create a Docker CLI plugin exposure.
    #[arg(long)]
    docker: bool,
    /// Pixi Global environment containing the command.
    #[arg(long, value_name = "NAME")]
    environment: Option<String>,
    /// Pixi package providing the version of a Docker CLI plugin.
    #[arg(long, value_name = "NAME")]
    package: Option<String>,
}

#[derive(Debug, Args)]
struct UnexposeArgs {
    /// Previously managed destination path.
    path: PathBuf,
}

#[derive(Debug, Args)]
struct PruneArgs {
    /// Number of newest non-current releases to retain.
    #[arg(long, value_name = "COUNT", default_value_t = 1)]
    keep: usize,
    /// Skip the destructive confirmation prompt.
    #[arg(long)]
    yes: bool,
}

fn run(command: Command) -> AppResult {
    let message = match command {
        Command::Shell => return runtime::shell(),
        Command::Run(args) => return runtime::run(&args.command),
        Command::Help => {
            return Cli::command().print_help().map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not print the help: {error}"),
                )
            });
        }
        Command::Install(args) => install::install(&args)?,
        Command::Uninstall(args) => uninstall::uninstall(&args)?,
        Command::Hook(args) => runtime::hook(args.shell)?,
        Command::HookLeaseAcquire(args) => {
            runtime::acquire_hook_parent_lease(args.pid, &args.existing_lease_id)?
        }
        Command::Generate(args) => generate::generate(&args)?,
        Command::Expose(args) => expose::expose(&args)?,
        Command::Unexpose(args) => expose::unexpose(&args.path)?,
        Command::Version => diagnostics::version()?,
        Command::Prune(args) => nfs::prune_command(&args)?,
        Command::Status => diagnostics::status()?,
    };
    println!("{}", message.trim_end());
    Ok(())
}

fn main() -> ExitCode {
    let result = docker_plugin::dispatch().unwrap_or_else(|| {
        runtime::dispatch_to_payload();
        run(Cli::parse().command.unwrap_or(Command::Shell))
    });
    match result {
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

        for command in [
            "install",
            "uninstall",
            "shell",
            "run",
            "hook",
            "generate",
            "expose",
            "unexpose",
            "version",
            "prune",
            "status",
            "help",
        ] {
            assert!(help.contains(command), "missing command {command}");
        }
    }

    #[test]
    fn run_preserves_command_arguments_as_separate_os_strings() {
        let cli = Cli::try_parse_from([
            "pixi-eden",
            "run",
            "printf",
            "%s",
            "",
            "two words",
            "--flag",
        ])
        .unwrap();
        let Some(Command::Run(args)) = cli.command else {
            panic!("run command was not parsed");
        };

        assert_eq!(args.command.len(), 5);
        assert_eq!(args.command[2], "");
        assert_eq!(args.command[3], "two words");
        assert_eq!(args.command[4], "--flag");
    }

    #[test]
    fn rejects_unknown_option_as_usage_error() {
        let error = Cli::try_parse_from(["pixi-eden", "status", "--unknown"]).unwrap_err();

        assert_eq!(error.exit_code(), eden_core::EXIT_USAGE);
    }
}
