use crate::child::Supervisor;
use crate::paths::{
    ACTIVE_RUNTIME_VARIABLE, Installation, STATE_FILE_VARIABLE, adopt_machine_id, discover,
};
use crate::{PROGRAM, Shell, nfs, transaction};
use eden_core::apply_scope;
use eden_core::atomic::remove_verified_regular;
use eden_core::lease::{LeaseError, LeaseGuard, LeaseKind, LeaseRegistry};
use eden_core::machine::{MACHINE_ID_VARIABLE, machine_id};
use eden_core::prompt::is_interactive;
use eden_core::safe_fs::{
    ensure_owned_directory, path_is_occupied, read_owned_file, validate_nfs_local_home,
    validate_owned_directory, validate_owned_regular_file,
};
use eden_core::state::{HomeMode, State, sha256_bytes};
use eden_core::{AppError, AppResult, ErrorKind, finish_with};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, memfd_create};
use rustix::io::{Errno, ioctl_fionread};
use rustix::pipe::{PipeFlags, pipe_with};
use serde::Deserialize;
use std::collections::HashSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const HOOK_LEASE_VARIABLE: &str = "PIXI_EDEN_HOOK_LEASE_ID";

/// The variables that enter the runtime, in the order in which they are exported.
type Activation = [(&'static str, OsString); 8];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EdenHomeApplyResult {
    result_version: u32,
    outcome: String,
    exit_code: i32,
}

pub fn run(command: &[OsString]) -> AppResult {
    let (program, arguments) = command
        .split_first()
        .ok_or_else(|| AppError::usage("run requires a command"))?;
    let state = discover()?.load()?;
    prepare_nfs_home(&state)?;
    let mut command = Command::new(program);
    command.args(arguments);
    run_leased(&state, LeaseKind::Run, &mut command)
}

pub fn shell() -> AppResult {
    if !is_interactive() || !std::io::stdout().is_terminal() {
        return Err(AppError::new(
            ErrorKind::User,
            "shell requires an interactive TTY",
        ));
    }
    if env::var_os(ACTIVE_RUNTIME_VARIABLE).is_some() {
        return Err(AppError::new(
            ErrorKind::User,
            "PixiEden is already active; nested shells are not supported",
        ));
    }
    let state = discover()?.load()?;
    prepare_nfs_home(&state)?;
    let startup = startup_file(&shell_startup(&state.direnv.path))?;
    let mut command = Command::new("/bin/bash");
    command
        .arg("--rcfile")
        .arg(format!("/dev/fd/{}", startup.as_raw_fd()))
        .arg("-i");
    run_leased(&state, LeaseKind::Shell, &mut command)
}

/// Run a command in the runtime while a lease protects the runtime from removal.
fn run_leased(state: &State, kind: LeaseKind, command: &mut Command) -> AppResult {
    // The arguments may hold secrets, and the message may end up in a CI log.
    let label = command.get_program().to_string_lossy().into_owned();
    command.envs(inherited_activation(state));
    let mut supervisor = Supervisor::new()?;
    let lease = lease_runtime(state, |registry| registry.acquire(kind))?;
    let result = supervisor.run(command).and_then(|status| {
        if status.success() {
            Ok(())
        } else {
            Err(AppError::external(label, status))
        }
    });
    finish_with(result, lease.release(), "lease release")
}

/// Take a lease, and require that the runtime is still the one that was verified before it.
fn lease_runtime(
    state: &State,
    acquire: impl FnOnce(&LeaseRegistry) -> Result<LeaseGuard, LeaseError>,
) -> AppResult<LeaseGuard> {
    let lease = acquire(&lease_registry(state)?)?;
    let installation = Installation::new(&state.state_dir);
    let refusal = match transaction::is_committing(&installation) {
        Err(error) => error,
        Ok(true) => AppError::new(
            ErrorKind::User,
            "an install has not completed; if it is not running any more, run the same `pixi-eden install` again to recover",
        ),
        Ok(false) => {
            if installation
                .load_declared()
                .is_ok_and(|current| current == *state)
            {
                return Ok(lease);
            }
            AppError::new(
                ErrorKind::User,
                "the runtime was updated or removed meanwhile; run the same command again",
            )
        }
    };
    finish_with(Err(refusal), lease.release(), "lease release")
}

pub fn lease_registry(state: &State) -> AppResult<LeaseRegistry> {
    // Creating the directory below must not bring a removed installation back.
    validate_owned_directory(&state.state_dir)?;
    let lease_dir = ensure_owned_directory(&Installation::new(&state.state_dir).lease_dir())?;
    Ok(LeaseRegistry::new(
        lease_dir,
        &state.machine_id,
        state.generation,
    )?)
}

/// Bash startup commands that evaluate the user's own startup file before the direnv hook.
///
/// The first command closes the descriptor that carries this file so that children never see it.
fn shell_startup(direnv: &Path) -> String {
    format!(
        "if [ -r \"$HOME/.bashrc\" ]; then . \"$HOME/.bashrc\"; fi\neval \"$({} hook bash)\"\n",
        shell_quote(direnv.as_os_str())
    )
}

/// Hold Bash startup commands in an anonymous file that the child inherits.
fn startup_file(contents: &str) -> AppResult<File> {
    let failure = |error: std::io::Error| {
        AppError::new(
            ErrorKind::System,
            format!("could not prepare the shell startup file: {error}"),
        )
    };
    let mut file = File::from(
        memfd_create("pixi-eden-bashrc", MemfdFlags::empty())
            .map_err(|error| failure(error.into()))?,
    );
    file.write_all(format!("exec {}<&-\n{contents}", file.as_raw_fd()).as_bytes())
        .map_err(failure)?;
    Ok(file)
}

/// Bring the machine-local home up to date before a runtime starts in NFS mode.
fn prepare_nfs_home(state: &State) -> AppResult {
    if state.home_mode != HomeMode::Nfs {
        return Ok(());
    }
    if let Some(shared) = nfs::drift(state) {
        eprintln!(
            "[{PROGRAM}] WARN shared release {shared} differs from the local payload {}; run `{}`",
            state.release.local_payload_version,
            nfs::update_command(state)
        );
    }
    let eden_home = require_nfs_home(state)?;
    // A script of an apply runs this, and that apply holds the lock until the script ends.
    if apply_scope::is_inside(&state.local_home) {
        return Ok(());
    }
    let result_dir = ensure_owned_directory(&state.data_dir.join("tmp"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let result_file = result_dir.join(format!(
        "eden-home-apply-{}-{stamp}.json",
        std::process::id()
    ));
    let mut apply = Command::new(&eden_home);
    apply
        .arg("apply")
        .arg("--local-home")
        .arg(&state.local_home)
        .arg("--result-file")
        .arg(&result_file)
        .env("HOME", &state.local_home)
        // Scripts find the runtime with this, as they cannot from the local home.
        .env(
            STATE_FILE_VARIABLE,
            Installation::new(&state.state_dir).state_file(),
        )
        .stdin(Stdio::null());
    // The standard output of `run` belongs to its command, so everything goes to standard error.
    let status = run_piped(apply, std::io::stderr()).map_err(|error| {
        AppError::new(
            ErrorKind::External,
            format!("could not execute {}: {error}", eden_home.display()),
        )
    })?;
    let Some(result) = take_apply_result(&result_file)? else {
        return Err(if status.success() {
            AppError::new(
                ErrorKind::External,
                "eden-home apply did not report its result",
            )
        } else {
            AppError::external("eden-home apply", status)
        });
    };
    match result.outcome.as_str() {
        "applied" if status.success() => Ok(()),
        "conflict" => {
            eprintln!(
                "[{PROGRAM}] WARN continuing with the dotfiles that were applied last, because local files conflict with their source"
            );
            Ok(())
        }
        "safety-failure" => Err(AppError::new(
            ErrorKind::User,
            format!(
                "eden-home apply could not use the local home safely (exit {})",
                result.exit_code
            ),
        )),
        _ => Err(AppError::external("eden-home apply", status)),
    }
}

/// Run a command to its end and forward its output, both streams in order.
///
/// chezmoi queries a terminal that it writes to, and discards what the user typed meanwhile, so
/// the command gets a pipe. Processes that it leaves running do not delay the return. Their
/// output is forwarded in the background for as long as this process runs.
fn run_piped(
    mut command: Command,
    mut output: impl Write + Send + 'static,
) -> std::io::Result<ExitStatus> {
    const POLL_INTERVAL: Timespec = Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    let (reader, writer) = pipe_with(PipeFlags::CLOEXEC)?;
    let mut reader = File::from(reader);
    command.stdout(writer.try_clone()?).stderr(writer);
    let mut child = command.spawn()?;
    // The command holds the write ends, and the pipe ends only when all of them are closed.
    drop(command);
    let mut buffer = [0; 8192];
    loop {
        let exited = child.try_wait()?;
        if let Some(status) = exited {
            // What the child wrote is in the pipe by now.
            let written = ioctl_fionread(&reader)?;
            let _ = std::io::copy(&mut (&reader).take(written), &mut output);
            std::thread::spawn(move || std::io::copy(&mut reader, &mut output));
            return Ok(status);
        }
        let mut readable = [PollFd::new(&reader, PollFlags::IN)];
        match poll(&mut readable, Some(&POLL_INTERVAL)) {
            Ok(0) | Err(Errno::INTR) => continue,
            result => result?,
        };
        match reader.read(&mut buffer)? {
            0 => return child.wait(),
            // An unwritable standard error must not stop the command.
            length => drop(output.write_all(&buffer[..length])),
        }
    }
}

/// Check, without running it, that eden-home prepared a safe local home for this runtime.
pub fn require_nfs_home(state: &State) -> AppResult<PathBuf> {
    let eden_home = eden_home_path(state);
    if !eden_home.is_file() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "eden-home is required in NFS mode; install it at {} and run `eden-home init --local-home {}`",
                eden_home.display(),
                shell_quote(state.local_home.as_os_str())
            ),
        ));
    }
    validate_nfs_local_home(&state.account_home, &state.local_home)?;
    let init_state = state.local_home.join(".local/state/eden-home/init.json");
    if !path_is_occupied(&init_state) {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "the local home is not initialized; run `eden-home init --local-home {}`",
                shell_quote(state.local_home.as_os_str())
            ),
        ));
    }
    validate_owned_regular_file(&init_state)?;
    Ok(eden_home)
}

pub fn eden_home_path(state: &State) -> PathBuf {
    state.launcher.path.with_file_name("eden-home")
}

fn take_apply_result(path: &Path) -> AppResult<Option<EdenHomeApplyResult>> {
    if !path_is_occupied(path) {
        return Ok(None);
    }
    let serialized = read_owned_file(path)?;
    remove_verified_regular(path, &sha256_bytes(&serialized))?;
    let result: EdenHomeApplyResult = serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::External,
            format!("invalid eden-home apply result: {error}"),
        )
    })?;
    if result.result_version != 1 {
        return Err(AppError::new(
            ErrorKind::External,
            format!(
                "unsupported eden-home apply result version: {}",
                result.result_version
            ),
        ));
    }
    Ok(Some(result))
}

pub fn hook(shell: Shell) -> AppResult<String> {
    let state = discover()?.load()?;
    if state.home_mode == HomeMode::Nfs {
        require_nfs_home(&state)?;
    }
    Ok(hook_script(&state, shell))
}

/// Build code that changes the calling shell only after its lease was registered.
fn hook_script(state: &State, shell: Shell) -> String {
    let shell = match shell {
        Shell::Bash => "bash",
        Shell::Zsh => "zsh",
    };
    let state_file = Installation::new(&state.state_dir).state_file();
    format!(
        "\
if __pixi_eden_lease=\"$({STATE_FILE_VARIABLE}={state_file} {binary} hook-lease-acquire --pid \"$$\" --existing-lease-id \"${{{HOOK_LEASE_VARIABLE}-}}\")\"; then
{exports}export {HOOK_LEASE_VARIABLE}=\"$__pixi_eden_lease\"
case $- in *i*) eval \"$({direnv} hook {shell})\" ;; esac
else
printf '%s\\n' '[{PROGRAM}] WARN the runtime was not activated in this shell' >&2
fi
unset __pixi_eden_lease
",
        state_file = shell_quote(state_file.as_os_str()),
        binary = shell_quote(state.binary.path.as_os_str()),
        direnv = shell_quote(state.direnv.path.as_os_str()),
        exports = activation_exports(state),
    )
}

/// Register the shell that evaluates the hook, reusing the lease it already holds.
pub fn acquire_hook_parent_lease(pid: u32, existing_lease_id: &str) -> AppResult<String> {
    let state = discover()?.load()?;
    let registry = lease_registry(&state)?;
    if registry.has_live_hook_parent_lease(existing_lease_id, pid)? {
        return Ok(existing_lease_id.to_owned());
    }
    let lease = lease_runtime(&state, |registry| {
        registry.acquire_for_process(LeaseKind::HookParent, pid)
    })?;
    Ok(lease.record().lease_id.clone())
}

pub fn activation_exports(state: &State) -> String {
    inherited_activation(state)
        .iter()
        .map(|(name, value)| format!("export {name}={}\n", shell_quote(value)))
        .collect()
}

/// The activation on top of the environment of this process.
fn inherited_activation(state: &State) -> Activation {
    let directory = |name| env::var_os(name).map(PathBuf::from);
    activation(
        state,
        inherited_path(),
        &project_environments(
            state,
            directory("PIXI_PROJECT_ROOT"),
            directory("CONDA_PREFIX"),
        ),
    )
}

/// The directories of the Pixi project environment that is already active, if any.
fn project_environments(
    state: &State,
    project_root: Option<PathBuf>,
    prefix: Option<PathBuf>,
) -> Vec<PathBuf> {
    // Without a project, the prefix belongs to Conda or to a Pixi Global tool.
    let Some(root) = project_root.filter(|root| root.is_absolute()) else {
        return Vec::new();
    };
    // Detached environments are outside the project. A Pixi Global tool that was started in the
    // project replaces the prefix with its own.
    let prefix =
        prefix.filter(|prefix| prefix.is_absolute() && !prefix.starts_with(&state.pixi_home));
    std::iter::once(root.join(".pixi/envs"))
        .chain(prefix)
        .collect()
}

/// Put the managed directories first, except that an active project environment stays before them.
fn activation(
    state: &State,
    inherited_path: impl IntoIterator<Item = PathBuf>,
    project_environments: &[PathBuf],
) -> Activation {
    let state_file = Installation::new(&state.state_dir).state_file();
    // Commands inside the runtime must name this host, see `adopt_machine_id`.
    let exported_machine_id = match state.home_mode {
        HomeMode::Nfs => None,
        HomeMode::Local => machine_id(),
    }
    .unwrap_or_else(|| state.machine_id.clone());
    let mut seen = HashSet::new();
    let (project_path, inherited_path): (Vec<_>, Vec<_>) =
        inherited_path.into_iter().partition(|path| {
            project_environments
                .iter()
                .any(|environment| path.starts_with(environment))
        });
    let managed_path = [
        state.data_dir.join("bin"),
        state.pixi_home.join("bin"),
        state
            .launcher
            .path
            .parent()
            .expect("the launcher has a parent")
            .to_path_buf(),
        state.local_home.join(".local/bin"),
    ];
    let path = project_path
        .into_iter()
        .chain(managed_path)
        .chain(inherited_path)
        .filter(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()));
    [
        ("HOME", state.local_home.clone().into()),
        ("PIXI_HOME", state.pixi_home.clone().into()),
        ("PIXI_CACHE_DIR", state.data_dir.join("cache").into()),
        ("PIXI_NO_PATH_UPDATE", "1".into()),
        (
            "PATH",
            env::join_paths(path).expect("entries split from PATH contain no separator"),
        ),
        (ACTIVE_RUNTIME_VARIABLE, "1".into()),
        (STATE_FILE_VARIABLE, state_file.into()),
        (MACHINE_ID_VARIABLE, exported_machine_id.into()),
    ]
}

fn inherited_path() -> Vec<PathBuf> {
    env::var_os("PATH")
        .map(|path| env::split_paths(&path).collect())
        .unwrap_or_default()
}

/// Adopt the identity of the installation, and replace this process with the installed payload
/// when this is only its launcher.
///
/// Every failure returns, so that the command itself runs here and reports the problem.
pub fn dispatch_to_payload() {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let is_command = |name: &str| arguments.first().is_some_and(|command| command == name);
    // An install is given its identity instead of finding it, and `install.sh` asks this very
    // file for its version.
    if ["install", "--version", "-V"]
        .iter()
        .any(|name| is_command(name))
    {
        return;
    }
    let Ok(state) = discover().and_then(|installation| installation.load_declared()) else {
        return;
    };
    adopt_machine_id(&state.home_mode, &state.machine_id);
    // Removing the payload has to work without it.
    if is_command("uninstall") {
        return;
    }
    let is_payload = env::current_exe()
        .and_then(fs::canonicalize)
        .is_ok_and(|current| current == state.binary.path);
    if is_payload || state.binary.verify().is_err() {
        return;
    }
    let error = Command::new(&state.binary.path).args(arguments).exec();
    eprintln!(
        "[{PROGRAM}] WARN could not execute {}: {error}",
        state.binary.path.display()
    );
}

/// Quote a value for Bash and Zsh, keeping every byte of one that is not UTF-8.
pub fn shell_quote(value: &OsStr) -> String {
    if let Some(text) = value.to_str() {
        return format!("'{}'", text.replace('\'', "'\\''"));
    }
    // The code around it is text, so `$'...'` spells the other bytes out.
    let escaped: String = value
        .as_bytes()
        .iter()
        .map(|&byte| match byte {
            b' '..=b'~' if byte != b'\'' && byte != b'\\' => char::from(byte).to_string(),
            _ => format!("\\x{byte:02x}"),
        })
        .collect();
    format!("$'{escaped}'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Fixture;
    use eden_test_support::write_executable;

    #[test]
    fn the_managed_path_precedes_the_inherited_one_without_duplicates() {
        let fixture = Fixture::nfs();
        let state = &fixture.state;
        let host = PathBuf::from("/host/pixi/bin");

        let activation = activation(
            state,
            [host.clone(), state.pixi_home.join("bin"), PathBuf::new()],
            &[],
        );

        assert_eq!(
            path_entries(&activation),
            [
                state.data_dir.join("bin"),
                state.pixi_home.join("bin"),
                state.account_home.join(".local/bin"),
                state.local_home.join(".local/bin"),
                host,
            ]
        );
    }

    #[test]
    fn an_active_project_environment_stays_before_the_managed_path() {
        let fixture = Fixture::new();
        let state = &fixture.state;
        let host = PathBuf::from("/host/pixi/bin");
        let global = state.pixi_home.join("envs/tool");
        for (prefix, project) in [
            ("/project/.pixi/envs/default", "/project/.pixi/envs/default"),
            (
                "/detached/project-1/envs/default",
                "/detached/project-1/envs/default",
            ),
            (global.to_str().unwrap(), "/project/.pixi/envs/default"),
        ] {
            let project = Path::new(project).join("bin");
            let environments =
                project_environments(state, Some("/project".into()), Some(prefix.into()));

            // The host entry stands for a startup file that prepends it in a nested shell.
            let activation = activation(
                state,
                [
                    host.clone(),
                    global.join("bin"),
                    project.clone(),
                    state.data_dir.join("bin"),
                    state.pixi_home.join("bin"),
                ],
                &environments,
            );

            assert_eq!(
                path_entries(&activation),
                [
                    project,
                    state.data_dir.join("bin"),
                    state.pixi_home.join("bin"),
                    state.account_home.join(".local/bin"),
                    host.clone(),
                    global.join("bin"),
                ]
            );
        }
    }

    #[test]
    fn a_prefix_without_a_project_is_no_project_environment() {
        let fixture = Fixture::new();
        for root in [None, Some(PathBuf::new())] {
            let environments =
                project_environments(&fixture.state, root, Some("/opt/conda".into()));
            assert!(environments.is_empty());
        }
    }

    fn path_entries(activation: &Activation) -> Vec<PathBuf> {
        let (_, path) = activation.iter().find(|(name, _)| *name == "PATH").unwrap();
        env::split_paths(path).collect()
    }

    #[test]
    fn a_command_runs_leased_in_the_activated_environment() {
        let fixture = Fixture::new();
        let output = fixture.context.root().join("output");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            r#"printf '%s\n' "$HOME" "$PIXI_HOME" "$2" "$3" >"$1"; ls "${PIXI_EDEN_STATE_FILE%/*}/leases" | grep -c '^lease-' >>"$1""#,
            "sh",
            output.to_str().unwrap(),
            "two words",
            "",
        ]);

        run_leased(&fixture.state, LeaseKind::Run, &mut command).unwrap();

        let state = &fixture.state;
        assert_eq!(
            fs::read_to_string(output).unwrap(),
            format!(
                "{}\n{}\ntwo words\n\n1\n",
                state.local_home.display(),
                state.pixi_home.display()
            )
        );
        assert!(lease_registry(state).unwrap().list().unwrap().is_empty());
    }

    #[test]
    fn a_runtime_that_changed_before_the_lease_is_not_used() {
        let fixture = Fixture::new();
        let mut updated = fixture.state.clone();
        updated.generation += 1;
        fs::write(
            fixture.installation().state_file(),
            serde_json::to_vec(&updated).unwrap(),
        )
        .unwrap();

        let error = run_leased(&fixture.state, LeaseKind::Run, &mut Command::new("true"));

        assert!(error.unwrap_err().message().contains("meanwhile"));
        assert!(
            lease_registry(&fixture.state)
                .unwrap()
                .list()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_failing_or_missing_command_releases_its_lease() {
        let fixture = Fixture::new();
        for (program, script, code) in [
            ("/bin/sh", "exit 19", 19),
            ("/bin/sh", "kill -TERM $$", 143),
            ("/nonexistent", "", 1),
        ] {
            let error = run_leased(
                &fixture.state,
                LeaseKind::Run,
                Command::new(program).args(["-c", script]),
            )
            .unwrap_err();
            assert_eq!(error.exit_code(), code);
        }
        let registry = lease_registry(&fixture.state).unwrap();
        assert!(registry.list().unwrap().is_empty());
    }

    /// Evaluate the hook in a real shell and print the resulting environment.
    fn evaluate_hook(fixture: &Fixture, flags: &[&str]) -> std::process::Output {
        let script = format!(
            "{}\nprintf 'direnv=%s\\n' \"${{DIRENV_HOOKED-}}\"; env",
            hook_script(&fixture.state, Shell::Bash)
        );
        fixture
            .context
            .isolated_command("bash")
            .args(["--norc", "--noprofile"])
            .args(flags)
            .args(["-c", &script])
            .output()
            .unwrap()
    }

    #[test]
    fn the_hook_activates_the_same_environment_as_run() {
        let fixture = Fixture::new();
        let state = &fixture.state;
        write_executable(&state.binary.path, "#!/bin/sh\necho lease-1\n");
        write_executable(&state.direnv.path, "#!/bin/sh\necho \"DIRENV_HOOKED=$2\"\n");
        for (flags, hooked) in [(&["-i"][..], "bash"), (&[], "")] {
            let output = evaluate_hook(&fixture, flags);
            let environment = String::from_utf8_lossy(&output.stdout);
            assert!(environment.contains(&format!("direnv={hooked}\n")));
            assert!(environment.contains("PIXI_EDEN_HOOK_LEASE_ID=lease-1\n"));
            assert!(!environment.contains("__pixi_eden_lease"));
            for (name, value) in activation(state, [], &[]) {
                if name == "PATH" {
                    continue;
                }
                let line = format!("{name}={}\n", value.to_string_lossy());
                assert!(environment.contains(&line), "missing {line}");
            }
        }
    }

    #[test]
    fn a_hook_without_a_lease_changes_nothing_and_continues() {
        let fixture = Fixture::new();
        write_executable(&fixture.state.binary.path, "#!/bin/sh\nexit 1\n");

        let output = evaluate_hook(&fixture, &[]);

        let environment = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success());
        assert!(environment.contains(&format!("HOME={}\n", fixture.context.home().display())));
        assert!(!environment.contains("PIXI_"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("was not activated"));
    }

    #[test]
    fn the_hook_is_valid_zsh() {
        let fixture = Fixture::new();
        let script = hook_script(&fixture.state, Shell::Zsh);
        assert!(script.contains("hook zsh"));
        if let Ok(output) = Command::new("zsh").args(["-n", "-c", &script]).output() {
            assert!(output.status.success());
        }
    }

    #[test]
    fn the_interactive_shell_reads_bashrc_before_the_direnv_hook() {
        let fixture = Fixture::new();
        write_executable(
            &fixture.state.direnv.path,
            "#!/bin/sh\necho 'echo direnv'\n",
        );
        fs::write(fixture.context.home().join(".bashrc"), "echo bashrc\n").unwrap();
        let startup = startup_file(&shell_startup(&fixture.state.direnv.path)).unwrap();
        let descriptor = startup.as_raw_fd();

        let output = fixture
            .context
            .isolated_command("bash")
            .arg("--rcfile")
            .arg(format!("/dev/fd/{descriptor}"))
            .args([
                "-ic",
                &format!("[ -e /dev/fd/{descriptor} ] || echo closed"),
            ])
            .output()
            .unwrap();

        // The system-wide startup file may print something first.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.ends_with("bashrc\ndirenv\nclosed\n"), "{stdout}");
    }

    #[test]
    fn quoting_preserves_spaces_and_quotes() {
        assert_eq!(
            shell_quote(OsStr::new("/tmp/two words/it's")),
            r"'/tmp/two words/it'\''s'"
        );
    }

    #[test]
    fn nfs_runtimes_require_an_initialized_and_safe_local_home() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::nfs();
        let state = &fixture.state;
        let expect = |text: &str| {
            let error = require_nfs_home(state).unwrap_err();
            assert!(error.message().contains(text), "{error}");
        };
        expect("eden-home is required");
        write_executable(&eden_home_path(state), "#!/bin/sh\nexit 99\n");
        expect("not initialized");
        let init_state = state.local_home.join(".local/state/eden-home/init.json");
        fs::create_dir_all(init_state.parent().unwrap()).unwrap();
        fs::write(&init_state, "{}").unwrap();
        require_nfs_home(state).unwrap();

        fs::set_permissions(&state.local_home, fs::Permissions::from_mode(0o777)).unwrap();
        expect("other users");
    }

    #[test]
    fn only_a_dotfiles_conflict_lets_the_runtime_start() {
        let fixture = Fixture::nfs();
        let state = &fixture.state;
        let init_state = state.local_home.join(".local/state/eden-home/init.json");
        fs::create_dir_all(init_state.parent().unwrap()).unwrap();
        fs::write(&init_state, "{}").unwrap();
        let apply = |outcome: &str, code: i32| {
            write_executable(
                &eden_home_path(state),
                format!(
                    "#!/bin/sh\n[ -z '{outcome}' ] || printf '{{\"result_version\":1,\"outcome\":\"{outcome}\",\"exit_code\":{code}}}' >\"$5\"\nexit {code}\n"
                ),
            );
            prepare_nfs_home(state)
        };
        apply("applied", 0).unwrap();
        apply("conflict", 1).unwrap();
        assert!(apply("safety-failure", 1).is_err());
        assert_eq!(apply("external-failure", 17).unwrap_err().exit_code(), 17);
        assert_eq!(apply("", 17).unwrap_err().exit_code(), 17);
        assert!(apply("", 0).is_err());
        assert_eq!(fs::read_dir(state.data_dir.join("tmp")).unwrap().count(), 0);
    }
}
