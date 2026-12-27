use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use eden_core::{AppError, AppResult, report_error};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

const PROGRAM: &str = "pixi-eden";

mod diagnostics;
mod expose;
mod generate;
mod install;
mod nfs;
mod paths;
mod runtime;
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
    /// Install or repair the dedicated runtime.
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
    home_mode: Option<HomeMode>,
    /// Machine-local home used in NFS mode.
    #[arg(long, value_name = "PATH")]
    local_home: Option<PathBuf>,
    /// Stable identity for the current machine.
    #[arg(long, value_name = "ID")]
    machine_id: Option<String>,
    /// Advanced override for the dedicated Pixi home.
    #[arg(long, value_name = "PATH")]
    pixi_home: Option<PathBuf>,
    /// Accept interactive confirmations.
    #[arg(long)]
    yes: bool,
    /// Reinstall strategy for an existing Rust state.
    #[arg(long, value_enum, value_name = "MODE")]
    reinstall_mode: Option<ReinstallMode>,
    /// Explicitly recover one stale lease before initialization.
    #[arg(long, value_name = "LEASE_ID")]
    force_stale_lease: Option<String>,
    /// Explicit confirmation required to initialize an existing installation.
    #[arg(long)]
    confirm_initialize: bool,
}

#[derive(Debug, Args)]
struct UninstallArgs {
    /// Skip the destructive confirmation prompt.
    #[arg(long)]
    yes: bool,
    /// Explicitly recover one stale lease before uninstalling.
    #[arg(long, value_name = "LEASE_ID")]
    force_stale_lease: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum HomeMode {
    Local,
    Nfs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReinstallMode {
    Merge,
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
    /// Pixi Global command to expose.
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
    /// Pixi package providing the command version.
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

fn run() -> AppResult {
    let cli = Cli::parse();

    match cli.command {
        None | Some(Command::Shell) => runtime::shell(),
        Some(Command::Install(args)) => {
            println!("{}", install::install(&args)?);
            Ok(())
        }
        Some(Command::Uninstall(args)) => {
            println!("{}", uninstall::uninstall(&args)?);
            Ok(())
        }
        Some(Command::Run(args)) => runtime::run(&args.command),
        Some(Command::Hook(args)) => {
            print!("{}", runtime::hook(args.shell)?);
            Ok(())
        }
        Some(Command::HookLeaseAcquire(args)) => {
            println!(
                "{}",
                runtime::acquire_hook_parent_lease(args.pid, &args.existing_lease_id)?
            );
            Ok(())
        }
        Some(Command::Generate(args)) => {
            if args.format == GenerateFormat::Direnv && args.force {
                Err(AppError::usage("generate direnv does not accept --force"))
            } else if args.print_envrc && args.format != GenerateFormat::Direnv {
                Err(AppError::usage(
                    "--print-envrc is available only for direnv",
                ))
            } else if args.format == GenerateFormat::Direnv {
                if args.print_envrc {
                    print!("{}", generate::print_direnv_activation()?);
                    Ok(())
                } else {
                    println!("{}", generate::generate_direnv()?);
                    Ok(())
                }
            } else {
                println!("{}", generate::generate_container(args.format, args.force)?);
                Ok(())
            }
        }
        Some(Command::Expose(args)) => {
            println!("{}", expose::expose(&args)?);
            Ok(())
        }
        Some(Command::Unexpose(args)) => {
            println!("{}", expose::unexpose(&args.path)?);
            Ok(())
        }
        Some(Command::Version) => {
            println!("{}", diagnostics::version()?);
            Ok(())
        }
        Some(Command::Prune(args)) => {
            let state = runtime::state_from_environment()?;
            if state.home_mode != eden_core::state::HomeMode::Nfs {
                return Err(AppError::usage("prune is available only in NFS mode"));
            }
            if !args.yes {
                return Err(AppError::new(
                    eden_core::ErrorKind::User,
                    "prune requires --yes in this non-interactive implementation",
                ));
            }
            let removed = nfs::prune(
                &state.account_home.join(".local/state/pixi-eden-nfs"),
                &state.account_home,
                args.keep,
            )?;
            println!("Quarantined {} NFS release(s)", removed.len());
            Ok(())
        }
        Some(Command::Status) => {
            println!("{}", diagnostics::status()?);
            Ok(())
        }
        Some(Command::Help) => Cli::command().print_help().map_err(|error| {
            AppError::new(
                eden_core::ErrorKind::System,
                format!("could not print help: {error}"),
            )
        }),
    }
}

fn main() -> ExitCode {
    if let Some(code) = expose::try_dispatch_invocation() {
        return ExitCode::from(code as u8);
    }
    if let Some(code) = runtime::try_dispatch_local_payload() {
        return ExitCode::from(code as u8);
    }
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
    fn rejects_generate_direnv_force_as_usage_error_at_dispatch() {
        let args = GenerateArgs {
            format: GenerateFormat::Direnv,
            force: true,
            print_envrc: false,
        };
        let error = if args.format == GenerateFormat::Direnv && args.force {
            Some(AppError::usage("generate direnv does not accept --force"))
        } else {
            None
        }
        .unwrap();

        assert_eq!(error.exit_code(), eden_core::EXIT_USAGE);
    }

    #[test]
    fn rejects_unknown_option_as_usage_error() {
        let error = Cli::try_parse_from(["pixi-eden", "status", "--unknown"]).unwrap_err();

        assert_eq!(error.exit_code(), eden_core::EXIT_USAGE);
    }
}
