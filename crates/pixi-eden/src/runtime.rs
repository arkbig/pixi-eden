use crate::Shell;
use eden_core::atomic::remove_verified_regular;
use eden_core::lease::{LeaseKind, LeaseRegistry};
use eden_core::safe_fs::{ensure_owned_directory, validate_owned_regular_file};
use eden_core::state::{State, load, sha256_file};
use eden_core::{AppError, AppResult, ErrorKind, child_exit_code};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EdenHomeApplyResult {
    result_version: u32,
    outcome: String,
    exit_code: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeEnvironment {
    pub values: BTreeMap<OsString, OsString>,
}

impl RuntimeEnvironment {
    #[cfg(test)]
    pub fn path(&self) -> Option<&OsStr> {
        self.values.get(OsStr::new("PATH")).map(OsString::as_os_str)
    }
}

pub fn run(command: &[OsString]) -> AppResult {
    if command.is_empty() {
        return Err(AppError::usage("run requires a command"));
    }
    let state = state_from_environment()?;
    prepare_nfs_home(&state)?;
    let runtime = environment_from_state(&state);
    run_managed(command, &state, &runtime)
}

fn run_managed(command: &[OsString], state: &State, runtime: &RuntimeEnvironment) -> AppResult {
    managed_with_lease(command, state, runtime, LeaseKind::Run)
}

fn managed_with_lease(
    command: &[OsString],
    state: &State,
    runtime: &RuntimeEnvironment,
    kind: LeaseKind,
) -> AppResult {
    let lease_dir =
        ensure_owned_directory(&state.state_dir.join("leases")).map_err(AppError::from)?;
    let registry = LeaseRegistry::new(lease_dir, &state.machine_id, state.generation)
        .map_err(AppError::from)?;
    let lease = registry.acquire(kind).map_err(AppError::from)?;
    let result = run_with_environment(command, runtime);
    match (result, lease.release()) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(original), Ok(())) => Err(original),
        (Ok(()), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("run completed but lease release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; lease release also failed: {release}"),
        )),
    }
}

pub fn shell() -> AppResult {
    shell_preflight(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        env::var_os("PIXI_EDEN_ACTIVE_RUNTIME").is_some(),
    )?;
    let state = state_from_environment()?;
    prepare_nfs_home(&state)?;
    let runtime = environment_from_state(&state);
    managed_with_lease(
        &[OsString::from("/bin/bash"), OsString::from("-i")],
        &state,
        &runtime,
        LeaseKind::Shell,
    )
}

fn prepare_nfs_home(state: &State) -> AppResult {
    if state.home_mode != eden_core::state::HomeMode::Nfs {
        return Ok(());
    }
    warn_nfs_drift(state);
    let eden_home = validate_nfs_eden_home(state)?;

    fn warn_nfs_drift(state: &State) {
        let shared_root = state.account_home.join(".local/state/pixi-eden-nfs");
        let Ok(shared) = crate::nfs::read_current(&shared_root) else {
            return;
        };
        let local = state
            .release
            .as_ref()
            .and_then(|release| release.shared_release_version.as_deref());
        if local != Some(shared.current_version.as_str()) {
            eprintln!(
                "[pixi-eden] WARN shared release {} differs from local payload {}; run `pixi-eden install`",
                shared.current_version,
                local.unwrap_or("unavailable")
            );
        }
    }
    let result_dir = ensure_owned_directory(&state.data_dir.join("tmp")).map_err(AppError::from)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let result_file = result_dir.join(format!(
        "eden-home-apply-{}-{stamp}.json",
        std::process::id()
    ));
    let output = Command::new(&eden_home)
        .arg("apply")
        .arg("--local-home")
        .arg(&state.local_home)
        .arg("--result-file")
        .arg(&result_file)
        .env("HOME", &state.local_home)
        .output()
        .map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not execute eden-home apply: {error}"),
            )
        })?;
    if !output.stdout.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
    }
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    let recorded = read_and_cleanup_eden_home_result(&result_file)?;
    match recorded.as_ref().map(|record| record.outcome.as_str()) {
        Some("applied") if output.status.success() => Ok(()),
        Some("conflict") => {
            eprintln!(
                "[pixi-eden] WARN eden-home apply conflict; continuing with last successfully applied dotfiles"
            );
            Ok(())
        }
        Some("safety-failure") => Err(AppError::new(
            ErrorKind::User,
            format!(
                "eden-home apply failed local home safety check (exit {})",
                recorded.map_or(child_exit_code(output.status), |record| record.exit_code)
            ),
        )),
        Some("external-failure") => Err(AppError::external("eden-home apply", output.status)),
        Some(other) => Err(AppError::new(
            ErrorKind::External,
            format!("eden-home apply reported an unknown outcome: {other}"),
        )),
        None => {
            if output.status.success() {
                Err(AppError::new(
                    ErrorKind::External,
                    "eden-home apply did not write its structured result file",
                ))
            } else {
                Err(AppError::external("eden-home apply", output.status))
            }
        }
    }
}

fn validate_nfs_eden_home(state: &State) -> AppResult<PathBuf> {
    let eden_home = state
        .launcher
        .path
        .parent()
        .ok_or_else(|| AppError::new(ErrorKind::System, "NFS launcher has no parent directory"))?
        .join("eden-home");
    if !eden_home.is_file() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "eden-home is required in NFS mode but was not found at {}",
                eden_home.display()
            ),
        ));
    }
    Ok(eden_home)
}

fn read_and_cleanup_eden_home_result(path: &Path) -> AppResult<Option<EdenHomeApplyResult>> {
    if !path.exists() && std::fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    validate_owned_regular_file(path).map_err(AppError::from)?;
    let hash = sha256_file(path).map_err(AppError::from)?;
    let serialized = std::fs::read(path).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not read eden-home result {}: {error}",
                path.display()
            ),
        )
    })?;
    remove_verified_regular(path, &hash).map_err(AppError::from)?;
    let parsed: EdenHomeApplyResult = serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::External,
            format!("invalid eden-home apply result: {error}"),
        )
    })?;
    if parsed.result_version != 1 {
        return Err(AppError::new(
            ErrorKind::External,
            format!(
                "unsupported eden-home apply result version: {}",
                parsed.result_version
            ),
        ));
    }
    Ok(Some(parsed))
}

fn shell_preflight(has_tty: bool, active_runtime: bool) -> AppResult {
    if !has_tty {
        return Err(AppError::new(
            ErrorKind::User,
            "shell requires an interactive TTY",
        ));
    }
    if active_runtime {
        return Err(AppError::new(
            ErrorKind::User,
            "PixiEden is already active; nested shells are not supported",
        ));
    }
    Ok(())
}

fn run_with_environment(command: &[OsString], runtime: &RuntimeEnvironment) -> AppResult {
    let status = Command::new(&command[0])
        .args(&command[1..])
        .env_clear()
        .envs(&runtime.values)
        .status()
        .map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!(
                    "could not execute {}: {error}",
                    command[0].to_string_lossy()
                ),
            )
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(AppError::external(
            command
                .iter()
                .map(|argument| argument.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            status,
        ))
    }
}

pub fn hook(shell: Shell) -> AppResult<String> {
    let state = state_from_environment()?;
    if state.home_mode == eden_core::state::HomeMode::Nfs {
        validate_nfs_eden_home(&state)?;
    }
    let runtime = environment_from_state(&state);
    activation_from_environment(&runtime, shell)
}

pub fn activation_from_environment(
    runtime: &RuntimeEnvironment,
    shell: Shell,
) -> AppResult<String> {
    let mut output = activation_exports(runtime)?;
    output.push_str(
        "PIXI_EDEN_HOOK_LEASE_ID=\"$(pixi-eden hook-lease-acquire --pid \"$$\" --existing-lease-id \"${PIXI_EDEN_HOOK_LEASE_ID-}\")\" || return 1\n\
export PIXI_EDEN_HOOK_LEASE_ID\n",
    );
    let direnv_shell = match shell {
        Shell::Bash => "bash",
        Shell::Zsh => "zsh",
    };
    output.push_str("if [ -n \"${PS1-}\" ] && command -v direnv >/dev/null 2>&1; then\n");
    output.push_str("  eval \"$(direnv hook ");
    output.push_str(direnv_shell);
    output.push_str(")\"\nfi\n");
    Ok(output)
}

pub fn acquire_hook_parent_lease(pid: u32, existing_lease_id: &str) -> AppResult<String> {
    let state = state_from_environment()?;
    if env::var_os("PIXI_EDEN_ACTIVE_RUNTIME").is_none() {
        return Err(AppError::new(
            ErrorKind::User,
            "hook parent lease requires an active PixiEden runtime",
        ));
    }
    let lease_dir =
        ensure_owned_directory(&state.state_dir.join("leases")).map_err(AppError::from)?;
    let registry = LeaseRegistry::new(lease_dir, &state.machine_id, state.generation)
        .map_err(AppError::from)?;
    if !existing_lease_id.is_empty()
        && registry
            .has_live_hook_parent_lease(existing_lease_id, pid)
            .map_err(AppError::from)?
    {
        return Ok(existing_lease_id.to_owned());
    }
    let lease = registry
        .acquire_for_process(LeaseKind::HookParent, pid)
        .map_err(AppError::from)?;
    Ok(lease.record().lease_id.clone())
}

pub(crate) fn activation_exports(runtime: &RuntimeEnvironment) -> AppResult<String> {
    let names = [
        "HOME",
        "PIXI_HOME",
        "PIXI_CACHE_DIR",
        "PIXI_NO_PATH_UPDATE",
        "PATH",
        "PIXI_EDEN_ACTIVE_RUNTIME",
        "PIXI_EDEN_STATE_FILE",
        "PIXI_EDEN_MACHINE_ID",
    ];
    let mut output = String::new();
    for name in names {
        let value = runtime.values.get(OsStr::new(name)).ok_or_else(|| {
            AppError::new(
                ErrorKind::System,
                format!("runtime environment is missing {name}"),
            )
        })?;
        output.push_str("export ");
        output.push_str(name);
        output.push('=');
        output.push_str(&shell_quote(value));
        output.push('\n');
    }
    Ok(output)
}

pub fn state_from_environment() -> AppResult<State> {
    let (state_file, state_dir, exists) = state_location_from_environment()?;
    if !exists {
        return Err(AppError::new(
            ErrorKind::User,
            format!("state file is unavailable: {}", state_file.display()),
        ));
    }
    load(&state_file, &state_dir).map_err(AppError::from)
}

pub fn state_location_from_environment() -> AppResult<(PathBuf, PathBuf, bool)> {
    if let Some(state_file) = env::var_os("PIXI_EDEN_STATE_FILE") {
        return explicit_state_location(PathBuf::from(state_file));
    }
    let account_home = environment_path("HOME")?;
    let state_home =
        environment_path_with_default("XDG_STATE_HOME", account_home.join(".local/state"))?;
    let local_state_dir = state_home.join("pixi-eden");
    let local_state_file = local_state_dir.join("state.json");
    if local_state_file.exists() || std::fs::symlink_metadata(&local_state_file).is_ok() {
        return Ok((local_state_file, local_state_dir, true));
    }
    let machine_id = env::var("PIXI_EDEN_MACHINE_ID")
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/machine-id")
                .ok()
                .map(|value| value.trim().to_owned())
        })
        .or_else(eden_core::state::fallback_machine_id)
        .ok_or_else(|| {
            AppError::new(
                ErrorKind::System,
                "could not resolve machine ID for NFS state",
            )
        })?;
    if !eden_core::state::machine_id_is_safe(&machine_id) {
        return Err(AppError::new(
            ErrorKind::User,
            "unsafe machine ID for NFS state",
        ));
    }
    let nfs_state_dir = account_home
        .join(".local/state/pixi-eden-nfs/machines")
        .join(machine_id);
    let nfs_state_file = nfs_state_dir.join("state.json");
    let nfs_exists = nfs_state_file.exists() || std::fs::symlink_metadata(&nfs_state_file).is_ok();
    if nfs_exists {
        Ok((nfs_state_file, nfs_state_dir, true))
    } else {
        Ok((local_state_file, local_state_dir, false))
    }
}

fn explicit_state_location(state_file: PathBuf) -> AppResult<(PathBuf, PathBuf, bool)> {
    if !state_file.is_absolute() {
        return Err(AppError::usage(format!(
            "PIXI_EDEN_STATE_FILE must be an absolute path: {}",
            state_file.display()
        )));
    }
    if state_file.file_name() != Some(OsStr::new("state.json")) {
        return Err(AppError::usage("PIXI_EDEN_STATE_FILE must name state.json"));
    }
    let state_dir = state_file
        .parent()
        .ok_or_else(|| AppError::usage("PIXI_EDEN_STATE_FILE must have a containing directory"))?
        .to_path_buf();
    let exists = state_file.exists() || std::fs::symlink_metadata(&state_file).is_ok();
    Ok((state_file, state_dir, exists))
}

pub fn try_dispatch_local_payload() -> Option<i32> {
    if env::var_os("PIXI_EDEN_PAYLOAD_DISPATCH").is_some() {
        return None;
    }
    if env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == OsStr::new("install"))
    {
        return None;
    }
    let state = state_from_environment().ok()?;
    let current = env::current_exe().ok()?.canonicalize().ok()?;
    let payload = state.binary.path.canonicalize().ok()?;
    if current == payload {
        return None;
    }
    let status = Command::new(&state.binary.path)
        .args(env::args_os().skip(1))
        .env("PIXI_EDEN_PAYLOAD_DISPATCH", "1")
        .status();
    Some(match status {
        Ok(status) => child_exit_code(status),
        Err(error) => {
            eprintln!(
                "[pixi-eden] ERROR could not dispatch local payload {}: {error}",
                state.binary.path.display()
            );
            1
        }
    })
}

pub fn environment_from_state(state: &State) -> RuntimeEnvironment {
    environment_from_state_and_path(state, inherited_path())
}

fn environment_from_state_and_path(
    state: &State,
    inherited: impl IntoIterator<Item = PathBuf>,
) -> RuntimeEnvironment {
    let account_bin = account_home_bin(&state.account_home);
    let path = deduplicate_path(
        std::iter::once(state.data_dir.join("bin"))
            .chain(std::iter::once(state.pixi_home.join("bin")))
            .chain(std::iter::once(account_bin))
            .chain(std::iter::once(state.local_home.join(".local/bin")))
            .chain(inherited),
    );
    let mut values = BTreeMap::new();
    values.insert(
        OsString::from("HOME"),
        state.local_home.clone().into_os_string(),
    );
    values.insert(
        OsString::from("PIXI_HOME"),
        state.pixi_home.clone().into_os_string(),
    );
    values.insert(
        OsString::from("PIXI_CACHE_DIR"),
        state.data_dir.join("cache").into_os_string(),
    );
    values.insert(OsString::from("PIXI_NO_PATH_UPDATE"), OsString::from("1"));
    values.insert(OsString::from("PATH"), join_paths(path));
    for (name, value) in env::vars_os() {
        if matches!(
            name.to_string_lossy().as_ref(),
            "HOME" | "PIXI_HOME" | "PIXI_CACHE_DIR" | "PIXI_NO_PATH_UPDATE" | "PATH"
        ) {
            continue;
        }
        values.entry(name).or_insert(value);
    }
    values.insert(
        OsString::from("PIXI_EDEN_ACTIVE_RUNTIME"),
        OsString::from("1"),
    );
    values.insert(
        OsString::from("PIXI_EDEN_STATE_FILE"),
        state.state_dir.join("state.json").into_os_string(),
    );
    values.insert(
        OsString::from("PIXI_EDEN_MACHINE_ID"),
        OsString::from(&state.machine_id),
    );
    RuntimeEnvironment { values }
}

pub fn inherited_path() -> impl Iterator<Item = PathBuf> {
    env::var_os("PATH")
        .into_iter()
        .flat_map(|path| env::split_paths(&path).collect::<Vec<_>>())
}

fn account_home_bin(account_home: &Path) -> PathBuf {
    env::var_os("XDG_BIN_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| account_home.join(".local/bin"))
}

fn deduplicate_path(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()))
        .collect()
}

fn join_paths(paths: Vec<PathBuf>) -> OsString {
    env::join_paths(paths).unwrap_or_else(|_| OsString::new())
}

pub(crate) fn shell_quote(value: &OsStr) -> String {
    let bytes = {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            value.as_bytes()
        }
        #[cfg(not(unix))]
        {
            return format!("'{}'", value.to_string_lossy().replace('\'', "'\\''"));
        }
    };
    let text = String::from_utf8_lossy(bytes);
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn environment_path(name: &str) -> AppResult<PathBuf> {
    let path = env::var_os(name)
        .ok_or_else(|| AppError::new(ErrorKind::User, format!("{name} is not set")))?;
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(AppError::usage(format!(
            "{name} must be an absolute path: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn environment_path_with_default(name: &str, default: PathBuf) -> AppResult<PathBuf> {
    match env::var_os(name) {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err(AppError::usage(format!(
                    "{name} must be an absolute path: {}",
                    path.display()
                )));
            }
            Ok(path)
        }
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_core::child_exit_code;
    use eden_core::state::{
        Artifact, HomeMode as StateHomeMode, ReleaseMetadata, STATE_VERSION, sha256_file,
    };
    use eden_test_support::TestContext;

    fn state(context: &TestContext) -> State {
        let data_dir = context.root().join("data/pixi-eden");
        let config_dir = context.root().join("config/pixi-eden");
        let state_dir = context.root().join("state/pixi-eden");
        let pixi_home = data_dir.join("pixi");
        for path in [
            data_dir.join("bin"),
            config_dir.clone(),
            state_dir.clone(),
            pixi_home.join("bin"),
            data_dir.join("cache"),
            context.home().join(".local/bin"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let binary = data_dir.join("bin/pixi-eden");
        let hook = config_dir.join("runtime.json");
        let pixi = pixi_home.join("bin/pixi");
        let direnv = pixi_home.join("bin/direnv");
        let launcher = context.home().join(".local/bin/pixi-eden");
        std::fs::write(&binary, b"binary").unwrap();
        std::fs::write(&hook, b"hook").unwrap();
        std::fs::write(&pixi, b"pixi").unwrap();
        std::fs::write(&direnv, b"direnv").unwrap();
        std::fs::write(&launcher, b"launcher").unwrap();
        let artifact = |path: &Path| Artifact {
            path: path.to_path_buf(),
            sha256: sha256_file(path).unwrap(),
            owner_uid: eden_core::safe_fs::current_uid(),
        };
        State {
            state_version: STATE_VERSION,
            machine_id: "test-machine".to_owned(),
            home_mode: StateHomeMode::Local,
            account_home: context.home().to_path_buf(),
            local_home: context.home().to_path_buf(),
            data_dir,
            config_dir,
            state_dir,
            pixi_home,
            binary: artifact(&binary),
            launcher: artifact(&launcher),
            runtime_artifact: artifact(&hook),
            pixi: artifact(&pixi),
            direnv: artifact(&direnv),
            generation: 1,
            release: Some(ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: env!("CARGO_PKG_VERSION").to_owned(),
            }),
            managed_roots: vec![
                context.root().join("data/pixi-eden"),
                context.root().join("config/pixi-eden"),
                context.root().join("state/pixi-eden"),
                context.home().join(".local/bin"),
            ],
        }
    }

    #[test]
    fn builds_deduplicated_managed_path_in_contract_order() {
        let context = TestContext::new();
        let state = state(&context);
        let runtime = environment_from_state(&state);
        let path = env::split_paths(runtime.path().unwrap()).collect::<Vec<_>>();

        assert_eq!(path[0], state.data_dir.join("bin"));
        assert_eq!(path[1], state.pixi_home.join("bin"));
        assert_eq!(path[2], state.account_home.join(".local/bin"));
        assert!(path.windows(2).all(|pair| pair[0] != pair[1]));
        assert_eq!(
            runtime.values.get(OsStr::new("HOME")),
            Some(&state.local_home.clone().into_os_string())
        );
        assert_eq!(
            runtime.values.get(OsStr::new("PIXI_HOME")),
            Some(&state.pixi_home.clone().into_os_string())
        );
        assert_eq!(
            runtime.values.get(OsStr::new("PIXI_CACHE_DIR")),
            Some(&state.data_dir.join("cache").into_os_string())
        );
        assert_eq!(
            runtime.values.get(OsStr::new("PIXI_NO_PATH_UPDATE")),
            Some(&OsString::from("1"))
        );
    }

    #[test]
    fn managed_pixi_precedes_unrelated_host_pixi() {
        let context = TestContext::new();
        let state = state(&context);
        let host_pixi = context.root().join("host-pixi/bin");
        std::fs::create_dir_all(&host_pixi).unwrap();
        let runtime = environment_from_state_and_path(
            &state,
            [host_pixi.clone(), state.pixi_home.join("bin")],
        );
        let path = env::split_paths(runtime.path().unwrap()).collect::<Vec<_>>();
        assert!(
            path.iter()
                .position(|value| value == &state.pixi_home.join("bin"))
                .unwrap()
                < path.iter().position(|value| value == &host_pixi).unwrap()
        );
    }

    #[test]
    fn explicit_state_file_survives_runtime_home_switch() {
        let context = TestContext::new();
        let state_file = context
            .root()
            .join("account/.local/state/pixi-eden-nfs/machines/test-machine/state.json");
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        std::fs::write(&state_file, b"state").unwrap();

        let (resolved, state_dir, exists) = explicit_state_location(state_file.clone()).unwrap();

        assert_eq!(resolved, state_file);
        assert_eq!(state_dir, state_file.parent().unwrap());
        assert!(exists);
    }

    #[test]
    fn exit_code_preserves_external_status() {
        let status = Command::new("sh").args(["-c", "exit 23"]).status().unwrap();

        assert_eq!(child_exit_code(status), 23);
    }

    #[test]
    fn exit_code_preserves_signal_status() {
        let status = Command::new("sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .unwrap();

        assert_eq!(child_exit_code(status), 143);
    }

    #[test]
    fn hook_and_run_share_the_same_environment_values() {
        let context = TestContext::new();
        let state = state(&context);
        let runtime = environment_from_state(&state);

        for shell in [Shell::Bash, Shell::Zsh] {
            let activation = activation_from_environment(&runtime, shell).unwrap();
            for name in [
                "HOME",
                "PIXI_HOME",
                "PIXI_CACHE_DIR",
                "PIXI_NO_PATH_UPDATE",
                "PATH",
                "PIXI_EDEN_ACTIVE_RUNTIME",
                "PIXI_EDEN_STATE_FILE",
                "PIXI_EDEN_MACHINE_ID",
            ] {
                assert!(activation.contains(&format!("export {name}=")));
                assert!(
                    activation
                        .contains(&shell_quote(runtime.values.get(OsStr::new(name)).unwrap()))
                );
            }
            let expected = match shell {
                Shell::Bash => "direnv hook bash",
                Shell::Zsh => "direnv hook zsh",
            };
            assert!(activation.contains(expected));
            let mut process = Command::new("bash")
                .args(["-n"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            use std::io::Write;
            process
                .stdin
                .take()
                .unwrap()
                .write_all(activation.as_bytes())
                .unwrap();
            assert!(process.wait().unwrap().success());
        }
        let bash_activation = activation_from_environment(&runtime, Shell::Bash).unwrap();
        assert!(bash_activation.contains("hook-lease-acquire"));
        assert!(bash_activation.contains("--pid \"$$\""));
    }

    #[test]
    fn shell_quote_preserves_spaces_and_single_quotes() {
        assert_eq!(
            shell_quote(OsStr::new("/tmp/two words/it's")),
            "'/tmp/two words/it'\\''s'"
        );
    }

    #[test]
    fn nfs_hook_preflight_requires_eden_home_without_applying_it() {
        let context = TestContext::new();
        let mut state = state(&context);
        state.home_mode = eden_core::state::HomeMode::Nfs;
        let eden_home = state.launcher.path.parent().unwrap().join("eden-home");
        std::fs::write(&eden_home, b"not executed").unwrap();

        assert_eq!(validate_nfs_eden_home(&state).unwrap(), eden_home);

        std::fs::remove_file(eden_home).unwrap();
        assert!(validate_nfs_eden_home(&state).is_err());
    }

    #[test]
    fn run_preserves_spaces_empty_arguments_and_quotes() {
        let context = TestContext::new();
        let state = state(&context);
        let output = context.root().join("arguments");
        let script = format!(
            r#"
printf '<%s>\n' "$@" > '{}'
"#,
            output.display()
        );
        let command = context.fake_command("record-arguments", &script);
        let runtime = environment_from_state_and_path(
            &state,
            [
                command.parent().unwrap().to_path_buf(),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ],
        );

        run_with_environment(
            &[
                OsString::from("record-arguments"),
                OsString::from("two words"),
                OsString::new(),
                OsString::from("it's quoted"),
            ],
            &runtime,
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "<two words>\n<>\n<it's quoted>\n"
        );
    }

    #[test]
    fn run_returns_child_failure_status() {
        let context = TestContext::new();
        let state = state(&context);
        let command = context.fake_command("failing-command", "exit 19");
        let runtime = environment_from_state_and_path(
            &state,
            [
                command.parent().unwrap().to_path_buf(),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ],
        );

        let error =
            run_with_environment(&[OsString::from("failing-command")], &runtime).unwrap_err();

        assert_eq!(error.exit_code(), 19);
    }

    #[test]
    fn managed_run_registers_a_live_lease_during_child_execution() {
        let context = TestContext::new();
        let state = state(&context);
        let observed = context.root().join("lease-count");
        let script = format!(
            r#"
find "$(dirname "$PIXI_EDEN_STATE_FILE")/leases" \
  -maxdepth 1 -type f -name 'lease-*.json' | wc -l > '{}'
"#,
            observed.display()
        );
        let command = context.fake_command("observe-lease", &script);
        let runtime = environment_from_state_and_path(
            &state,
            [
                command.parent().unwrap().to_path_buf(),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ],
        );

        run_managed(&[OsString::from("observe-lease")], &state, &runtime).unwrap();

        assert_eq!(std::fs::read_to_string(observed).unwrap().trim(), "1");
        assert_eq!(
            std::fs::read_dir(state.state_dir.join("leases"))
                .unwrap()
                .filter(|entry| {
                    entry.as_ref().is_ok_and(|entry| {
                        entry.file_name().to_string_lossy().starts_with("lease-")
                    })
                })
                .count(),
            0
        );
    }

    #[test]
    fn shell_preflight_requires_tty_and_rejects_nesting() {
        assert!(
            shell_preflight(false, false)
                .unwrap_err()
                .to_string()
                .contains("interactive TTY")
        );
        assert!(
            shell_preflight(true, true)
                .unwrap_err()
                .to_string()
                .contains("nested shells")
        );
        shell_preflight(true, false).unwrap();
    }

    #[test]
    fn nfs_runtime_requires_eden_home_and_degrades_only_conflicts() {
        let context = TestContext::new();
        let mut state = state(&context);
        state.home_mode = eden_core::state::HomeMode::Nfs;
        let local_home = context.root().join("nfs-local-home");
        std::fs::create_dir(&local_home).unwrap();
        state.local_home = local_home.clone();
        let launcher_dir = state.launcher.path.parent().unwrap().to_path_buf();
        let missing = prepare_nfs_home(&state).unwrap_err();
        assert!(missing.to_string().contains("eden-home is required"));

        let script = r#"
result_file=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --result-file) result_file=$2; shift 2 ;;
    *) shift ;;
  esac
done
printf '{"result_version":1,"outcome":"conflict","exit_code":1}\n' > "$result_file"
exit 1
"#;
        std::fs::write(
            launcher_dir.join("eden-home"),
            format!("#!/usr/bin/env bash\nset -eu\n{script}\n"),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(launcher_dir.join("eden-home"))
                .unwrap()
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(launcher_dir.join("eden-home"), permissions).unwrap();
        }
        prepare_nfs_home(&state).unwrap();

        let applied_script = r#"
result_file=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --result-file) result_file=$2; shift 2 ;;
    *) shift ;;
  esac
done
printf '{"result_version":1,"outcome":"applied","exit_code":0}\n' > "$result_file"
exit 0
"#;
        std::fs::write(
            launcher_dir.join("eden-home"),
            format!("#!/usr/bin/env bash\nset -eu\n{applied_script}\n"),
        )
        .unwrap();
        prepare_nfs_home(&state).unwrap();

        std::fs::write(
            launcher_dir.join("eden-home"),
            "#!/usr/bin/env bash\nexit 17\n",
        )
        .unwrap();
        assert_eq!(prepare_nfs_home(&state).unwrap_err().exit_code(), 17);
    }
}
