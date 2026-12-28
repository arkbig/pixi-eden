use crate::{HomeMode, InstallArgs, ReinstallMode, nfs};
use eden_core::atomic::{
    AtomicWrite, atomic_write, atomic_write_many, remove_verified_regular, restore_verified_backup,
};
use eden_core::lease::LeaseRegistry;
use eden_core::lock::{LockError, LockKind, LockStatus, ShortLock, recover_stale_lock};
use eden_core::safe_fs::{
    ensure_owned_directory, validate_absolute_path, validate_owned_directory,
    validate_owned_regular_file,
};
use eden_core::state::{
    Artifact, HomeMode as StateHomeMode, ReleaseMetadata, STATE_VERSION, State, machine_id_is_safe,
};
use eden_core::{AppError, AppResult, ErrorKind, safe_fs::current_uid};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use tar::EntryType;

const PIXI_VERSION: &str = "0.87.0";
const PIXI_URL: &str = "https://github.com/prefix-dev/pixi/releases/download/v0.87.0/pixi-x86_64-unknown-linux-musl.tar.gz";
const PIXI_SHA256: &str = "8b101f60fcd7a3792e5788f92477f9e5d77ab7aa57f30ab25e244fbf7bac6aa7";
const DIRENV_VERSION: &str = "2.38.2";
const DIRENV_URL: &str =
    "https://github.com/direnv/direnv/releases/download/v2.38.2/direnv.linux-amd64";
const DIRENV_SHA256: &str = "148820a187930d36ca6a204504e5cdb30d8396cd1a97e64c3b3f10d793c11247";
const DOWNLOAD_LIMIT: u64 = 50 * 1024 * 1024;
const TRANSACTION_NAME: &str = "install-transaction-v1.json";
const FINALIZED_TRANSACTION_NAME: &str = "install-transaction-finalized-v1.json";

trait Downloader {
    fn fetch(&self, url: &str) -> AppResult<Vec<u8>>;
}

struct HttpDownloader;

impl Downloader for HttpDownloader {
    fn fetch(&self, url: &str) -> AppResult<Vec<u8>> {
        let mut response = ureq::get(url).call().map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not download {url}: {error}"),
            )
        })?;
        response
            .body_mut()
            .with_config()
            .limit(DOWNLOAD_LIMIT)
            .read_to_vec()
            .map_err(|error| {
                AppError::new(
                    ErrorKind::External,
                    format!("could not read download from {url}: {error}"),
                )
            })
    }
}

#[derive(Debug, Clone)]
struct DependencySpec {
    pixi_url: &'static str,
    pixi_sha256: String,
    direnv_url: &'static str,
    direnv_sha256: String,
}

impl Default for DependencySpec {
    fn default() -> Self {
        Self {
            pixi_url: PIXI_URL,
            pixi_sha256: PIXI_SHA256.to_owned(),
            direnv_url: DIRENV_URL,
            direnv_sha256: DIRENV_SHA256.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct RuntimeEnvironment {
    home: PathBuf,
    pixi_home: PathBuf,
    command_bin: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    cache_dir: PathBuf,
}

#[derive(Debug, Clone)]
struct InstallRequest {
    account_home: PathBuf,
    data_home: PathBuf,
    config_home: PathBuf,
    state_home: PathBuf,
    machine_id: String,
    pixi_home: Option<PathBuf>,
    bin_home: PathBuf,
    home_mode: StateHomeMode,
    local_home: PathBuf,
}

#[derive(Debug)]
struct InstallPaths {
    account_home: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    pixi_home: PathBuf,
    command_bin: PathBuf,
    cache_dir: PathBuf,
    binary_path: PathBuf,
    launcher_path: PathBuf,
    runtime_path: PathBuf,
    pixi_path: PathBuf,
    direnv_path: PathBuf,
    state_file: PathBuf,
    shared_release_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallAction {
    Fresh,
    Merge,
    Initialize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallTransaction {
    version: u32,
    action: String,
    state_dir: PathBuf,
    entries: Vec<InstallTransactionEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallTransactionEntry {
    path: PathBuf,
    backup: PathBuf,
    original_sha256: Option<String>,
    replacement_sha256: String,
}

struct InstallTransactionPayload<'a> {
    state: &'a [u8],
    runtime: &'a [u8],
    cli: &'a [u8],
    pixi: &'a [u8],
    direnv: &'a [u8],
    include_launcher: bool,
}

pub fn install(args: &InstallArgs) -> AppResult<String> {
    if args.force_stale_lease.is_some() && args.reinstall_mode != Some(ReinstallMode::Initialize) {
        return Err(AppError::usage(
            "--force-stale-lease requires --reinstall-mode initialize",
        ));
    }
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(AppError::new(
            ErrorKind::System,
            "initial Rust installer supports only x86_64 Linux",
        ));
    }
    let home_mode = args.home_mode.unwrap_or(HomeMode::Local);
    if home_mode == HomeMode::Local && args.local_home.is_some() {
        return Err(AppError::usage(
            "--local-home is available only with --home-mode nfs",
        ));
    }
    let account_home = environment_path("HOME", None)?;
    let local_home = match home_mode {
        HomeMode::Local => account_home.clone(),
        HomeMode::Nfs => {
            let path = args
                .local_home
                .clone()
                .ok_or_else(|| AppError::usage("--local-home is required with --home-mode nfs"))?;
            crate::paths::validate_local_home(&account_home, &path).map_err(AppError::from)?
        }
    };
    warn_old_bash_installation(
        &account_home,
        &[
            ("XDG_DATA_HOME", account_home.join(".local/share")),
            ("XDG_CONFIG_HOME", account_home.join(".config")),
            ("XDG_STATE_HOME", account_home.join(".local/state")),
        ],
    );
    let request = InstallRequest {
        account_home: account_home.clone(),
        data_home: match home_mode {
            HomeMode::Local => {
                environment_path("XDG_DATA_HOME", Some(&account_home.join(".local/share")))?
            }
            HomeMode::Nfs => local_home.join(".local/share"),
        },
        config_home: match home_mode {
            HomeMode::Local => {
                environment_path("XDG_CONFIG_HOME", Some(&account_home.join(".config")))?
            }
            HomeMode::Nfs => local_home.join(".local/config"),
        },
        state_home: account_home.join(".local/state"),
        machine_id: resolve_machine_id(args.machine_id.as_deref())?,
        pixi_home: args.pixi_home.clone(),
        bin_home: environment_path("XDG_BIN_HOME", Some(&account_home.join(".local/bin")))?,
        home_mode: match home_mode {
            HomeMode::Local => StateHomeMode::Local,
            HomeMode::Nfs => StateHomeMode::Nfs,
        },
        local_home,
    };
    let cli = fs::read(env::current_exe().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve current executable: {error}"),
        )
    })?)
    .map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read current executable: {error}"),
        )
    })?;
    let paths = resolve_paths(&request)?;
    ensure_owned_directory(&paths.state_dir).map_err(AppError::from)?;
    let lock_path = paths.state_dir.join(".install.lock");
    let lock = acquire_installer_lock(&lock_path)?;
    let result = (|| {
        recover_install_transaction(&paths)?;
        let action = select_install_action(args, &paths)?;
        install_with_recovery(
            &request,
            &HttpDownloader,
            DependencySpec::default(),
            &cli,
            action,
            args.force_stale_lease.as_deref(),
            args.yes,
        )
    })();
    match (result, lock.release()) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(original), Ok(())) => Err(original),
        (Ok(_), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("install completed but installer lock release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; installer lock release also failed: {release}"),
        )),
    }
}

pub(crate) fn ensure_no_global_exposures(state: &State) -> AppResult {
    let output = std::process::Command::new(&state.pixi.path)
        .args(["global", "list", "--json"])
        .env("PIXI_HOME", &state.pixi_home)
        .output()
        .map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not inspect Pixi Global exposures: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(AppError::external("pixi global list --json", output.status));
    }
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        AppError::new(
            ErrorKind::External,
            format!("could not decode Pixi Global metadata: {error}"),
        )
    })?;
    if metadata.as_array().is_some_and(|environments| {
        environments.iter().any(|environment| {
            environment
                .get("exposed")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|exposed| !exposed.is_empty())
        })
    }) {
        return Err(AppError::new(
            ErrorKind::User,
            "remove PixiEden exposures with `pixi-eden unexpose`, then remove their Pixi Global exposed names with `pixi global expose remove NAME`, before initialize or uninstall",
        ));
    }
    Ok(())
}

#[cfg(test)]
fn install_with(
    request: &InstallRequest,
    downloader: &impl Downloader,
    spec: DependencySpec,
    cli: &[u8],
    action: InstallAction,
) -> AppResult<String> {
    install_with_recovery(request, downloader, spec, cli, action, None, false)
}

fn install_with_recovery(
    request: &InstallRequest,
    downloader: &impl Downloader,
    spec: DependencySpec,
    cli: &[u8],
    action: InstallAction,
    force_stale_lease: Option<&str>,
    assume_yes: bool,
) -> AppResult<String> {
    let operation_lock = if request.home_mode == StateHomeMode::Nfs {
        let paths = resolve_paths(request)?;
        Some(crate::nfs::acquire_operation_lock(
            paths
                .shared_release_root
                .as_deref()
                .expect("NFS paths contain a shared release root"),
        )?)
    } else {
        None
    };
    let result = install_with_locked(
        request,
        downloader,
        spec,
        cli,
        action,
        force_stale_lease,
        assume_yes,
    );
    match (
        result,
        operation_lock.map(|lock| lock.release()).transpose(),
    ) {
        (result, Ok(_)) => result,
        (Ok(_), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("install completed but NFS operation lock release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; NFS operation lock release also failed: {release}"),
        )),
    }
}

fn install_with_locked(
    request: &InstallRequest,
    downloader: &impl Downloader,
    spec: DependencySpec,
    cli: &[u8],
    action: InstallAction,
    force_stale_lease: Option<&str>,
    assume_yes: bool,
) -> AppResult<String> {
    let paths = resolve_paths(request)?;
    recover_install_transaction(&paths)?;
    let existing = if paths.state_file.exists() || fs::symlink_metadata(&paths.state_file).is_ok() {
        Some(eden_core::state::load(&paths.state_file, &paths.state_dir).map_err(AppError::from)?)
    } else {
        None
    };
    if let Some(state) = existing.as_ref() {
        validate_reinstall_identity(request, &paths, state)?;
        match action {
            InstallAction::Fresh => {
                return Err(AppError::usage(
                    "existing Rust installation requires an explicit reinstall mode",
                ));
            }
            InstallAction::Merge => {
                return Ok(format!(
                    "Existing Rust PixiEden installation is verified; merge kept all managed artifacts at generation {}",
                    state.generation
                ));
            }
            InstallAction::Initialize => {
                if env::var_os("PIXI_EDEN_ACTIVE_RUNTIME").is_some() {
                    return Err(AppError::new(
                        ErrorKind::User,
                        "cannot initialize an active PixiEden runtime",
                    ));
                }
            }
        }
    } else if action != InstallAction::Fresh {
        return Err(AppError::usage(
            "reinstall mode requires an existing Rust installation",
        ));
    }
    let shared_release = if request.home_mode == StateHomeMode::Nfs {
        let shared_root = paths
            .shared_release_root
            .as_deref()
            .expect("NFS paths contain a shared release root");
        Some(resolve_nfs_shared_release(
            shared_root,
            env!("CARGO_PKG_VERSION"),
            cli,
        )?)
    } else {
        None
    };
    let (payload_cli, payload_version) = match &shared_release {
        Some(release) => {
            let release_binary = release.release_dir.join("pixi-eden");
            let bytes = fs::read(&release_binary).map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!(
                        "could not read verified shared release {}: {error}",
                        release_binary.display()
                    ),
                )
            })?;
            (bytes, release.current_version.clone())
        }
        None => (cli.to_vec(), env!("CARGO_PKG_VERSION").to_owned()),
    };
    let launcher_shared_verified =
        if fs::symlink_metadata(&paths.launcher_path).is_ok_and(|metadata| metadata.is_file()) {
            let launcher_hash =
                eden_core::state::sha256_file(&paths.launcher_path).map_err(AppError::from)?;
            if request.home_mode == StateHomeMode::Nfs {
                let shared_root = paths
                    .shared_release_root
                    .as_deref()
                    .expect("NFS paths contain a shared release root");
                launcher_hash == sha256_bytes(cli)
                    || launcher_hash == sha256_bytes(&payload_cli)
                    || existing
                        .as_ref()
                        .is_some_and(|state| state.launcher.sha256 == launcher_hash)
                    || nfs::known_release_has_binary(shared_root, &launcher_hash)?
            } else {
                launcher_hash == sha256_bytes(cli)
            }
        } else {
            false
        };
    let launcher_bytes = if launcher_shared_verified {
        fs::read(&paths.launcher_path).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!(
                    "could not read verified shared launcher {}: {error}",
                    paths.launcher_path.display()
                ),
            )
        })?
    } else {
        payload_cli.clone()
    };
    for path in [
        &paths.binary_path,
        &paths.launcher_path,
        &paths.runtime_path,
        &paths.pixi_path,
        &paths.direnv_path,
    ] {
        if action == InstallAction::Fresh
            && !(launcher_shared_verified && path == &paths.launcher_path)
            && (path.exists() || fs::symlink_metadata(path).is_ok())
        {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "refusing to overwrite existing artifact: {}",
                    path.display()
                ),
            ));
        }
    }

    let pixi_archive = downloader.fetch(spec.pixi_url)?;
    verify_sha256("Pixi archive", &pixi_archive, &spec.pixi_sha256)?;
    let pixi = extract_pixi(&pixi_archive)?;
    let direnv = downloader.fetch(spec.direnv_url)?;
    verify_sha256("direnv binary", &direnv, &spec.direnv_sha256)?;

    ensure_owned_directory(&paths.data_dir).map_err(AppError::from)?;
    ensure_owned_directory(&paths.config_dir).map_err(AppError::from)?;
    ensure_owned_directory(&paths.state_dir).map_err(AppError::from)?;
    ensure_owned_directory(&paths.pixi_home).map_err(AppError::from)?;
    ensure_owned_directory(&paths.cache_dir).map_err(AppError::from)?;
    ensure_owned_directory(paths.binary_path.parent().unwrap()).map_err(AppError::from)?;
    ensure_owned_directory(paths.launcher_path.parent().unwrap()).map_err(AppError::from)?;
    ensure_owned_directory(paths.pixi_path.parent().unwrap()).map_err(AppError::from)?;

    let runtime = RuntimeEnvironment {
        home: paths.account_home.clone(),
        pixi_home: paths.pixi_home.clone(),
        command_bin: paths.command_bin.clone(),
        data_dir: paths.data_dir.clone(),
        config_dir: paths.config_dir.clone(),
        state_dir: paths.state_dir.clone(),
        cache_dir: paths.cache_dir.clone(),
    };
    let runtime_bytes = serde_json::to_vec_pretty(&runtime).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode runtime environment: {error}"),
        )
    })?;
    let state = State {
        state_version: STATE_VERSION,
        machine_id: request.machine_id.clone(),
        home_mode: request.home_mode.clone(),
        account_home: paths.account_home.clone(),
        local_home: request.local_home.clone(),
        data_dir: paths.data_dir.clone(),
        config_dir: paths.config_dir.clone(),
        state_dir: paths.state_dir.clone(),
        pixi_home: paths.pixi_home.clone(),
        binary: artifact(&paths.binary_path, &payload_cli),
        launcher: artifact(&paths.launcher_path, &launcher_bytes),
        runtime_artifact: artifact(&paths.runtime_path, &runtime_bytes),
        pixi: artifact(&paths.pixi_path, &pixi),
        direnv: artifact(&paths.direnv_path, &direnv),
        generation: existing.as_ref().map_or(1, |state| state.generation + 1),
        release: Some(ReleaseMetadata {
            shared_release_version: shared_release
                .as_ref()
                .map(|release| release.current_version.clone()),
            local_payload_version: payload_version,
        }),
        managed_roots: vec![
            paths.data_dir.clone(),
            paths.config_dir.clone(),
            paths.state_dir.clone(),
            paths.pixi_home.clone(),
            paths.command_bin.clone(),
        ],
    };
    let state_bytes = serde_json::to_vec_pretty(&state).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode installation state: {error}"),
        )
    })?;
    let mut writes = Vec::with_capacity(6);
    writes.push(AtomicWrite::new(&paths.binary_path, &payload_cli, 0o755));
    if !launcher_shared_verified {
        writes.push(AtomicWrite::new(
            &paths.launcher_path,
            &launcher_bytes,
            0o755,
        ));
    }
    writes.push(AtomicWrite::new(&paths.runtime_path, &runtime_bytes, 0o600));
    writes.push(AtomicWrite::new(&paths.pixi_path, &pixi, 0o755));
    writes.push(AtomicWrite::new(&paths.direnv_path, &direnv, 0o755));
    writes.push(AtomicWrite::new(&paths.state_file, &state_bytes, 0o600));
    let transaction = install_transaction(
        &paths,
        &existing,
        InstallTransactionPayload {
            state: &state_bytes,
            runtime: &runtime_bytes,
            cli: &payload_cli,
            pixi: &pixi,
            direnv: &direnv,
            include_launcher: !launcher_shared_verified,
        },
    );
    let transaction_path = paths.state_dir.join(TRANSACTION_NAME);
    let transaction_bytes = serde_json::to_vec_pretty(&transaction).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode install transaction: {error}"),
        )
    })?;
    atomic_write(AtomicWrite::new(
        &transaction_path,
        &transaction_bytes,
        0o600,
    ))
    .map_err(AppError::from)?;
    let deletion = if action == InstallAction::Initialize {
        let lease_dir =
            ensure_owned_directory(&paths.state_dir.join("leases")).map_err(AppError::from)?;
        let existing = existing
            .as_ref()
            .expect("initialize requires an existing state");
        let registry = LeaseRegistry::new(lease_dir, &request.machine_id, existing.generation)
            .map_err(AppError::from)?;
        crate::uninstall::recover_requested_lease(force_stale_lease, assume_yes, &registry)?;
        let deletion = registry.begin_deletion().map_err(AppError::from)?;
        if let Err(original) = ensure_no_global_exposures(existing) {
            if let Err(cleanup) = deletion.finish() {
                return Err(AppError::new(
                    ErrorKind::System,
                    format!("{original}; could not clear deleting marker: {cleanup}"),
                ));
            }
            return Err(original);
        }
        Some(deletion)
    } else {
        None
    };
    if let Err(original) = atomic_write_many(&writes) {
        if let Err(recovery) = recover_install_transaction(&paths) {
            return Err(AppError::new(
                ErrorKind::System,
                format!("{original}; install recovery also failed: {recovery}"),
            ));
        }
        return Err(AppError::from(original));
    }
    if let Some(deletion) = deletion {
        deletion.finish().map_err(AppError::from)?;
    }
    if let Err(original) = eden_core::state::load(&paths.state_file, &paths.state_dir) {
        if let Err(recovery) = recover_install_transaction(&paths) {
            return Err(AppError::new(
                ErrorKind::System,
                format!("{original}; install recovery also failed: {recovery}"),
            ));
        }
        return Err(AppError::from(original));
    }
    finalize_install_transaction(&paths)?;
    let mut message = format!(
        "Installed Pixi {PIXI_VERSION} and direnv {DIRENV_VERSION} at {}",
        paths.data_dir.display()
    );
    if request.home_mode == StateHomeMode::Nfs
        && !paths
            .launcher_path
            .parent()
            .is_some_and(|parent| parent.join("eden-home").exists())
    {
        message.push_str(
            "\neden-home is not installed; NFS shell/run will remain unavailable. Install eden-home and run `eden-home init` for the host-local home.",
        );
        eprintln!(
            "[pixi-eden] WARN partial NFS install: install eden-home and initialize {}",
            paths.account_home.display()
        );
    }
    Ok(message)
}

pub(crate) fn acquire_installer_lock(path: &Path) -> AppResult<ShortLock> {
    match ShortLock::acquire(path, LockKind::State, "installer") {
        Ok(lock) => Ok(lock),
        Err(LockError::Unavailable {
            status: LockStatus::Stale,
            ..
        }) => {
            recover_stale_lock(path).map_err(AppError::from)?;
            ShortLock::acquire(path, LockKind::State, "installer").map_err(AppError::from)
        }
        Err(error) => Err(AppError::from(error)),
    }
}

fn resolve_nfs_shared_release(
    shared_root: &Path,
    cli_version: &str,
    cli: &[u8],
) -> AppResult<nfs::SharedRelease> {
    let current_path = shared_root.join("current.json");
    if current_path.exists() || fs::symlink_metadata(&current_path).is_ok() {
        let current = nfs::read_current(shared_root)?;
        if compare_semver(cli_version, &current.current_version) == std::cmp::Ordering::Less {
            return Ok(current);
        }
    }
    nfs::publish_under_operation_lock(shared_root, cli_version, cli)
}

fn compare_semver(left: &str, right: &str) -> std::cmp::Ordering {
    let parse = |value: &str| -> Option<(u64, u64, u64)> {
        let mut parts = value.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some((major, minor, patch))
    };
    match (parse(left), parse(right)) {
        (Some(left), Some(right)) => left.cmp(&right),
        _ => left.cmp(right),
    }
}

fn resolve_paths(request: &InstallRequest) -> AppResult<InstallPaths> {
    let account_home = validate_owned_directory(&request.account_home).map_err(AppError::from)?;
    for path in [
        &request.data_home,
        &request.config_home,
        &request.state_home,
    ] {
        validate_absolute_path(path).map_err(AppError::from)?;
    }
    let pixi_home = request
        .pixi_home
        .clone()
        .unwrap_or_else(|| request.data_home.join("pixi-eden/pixi"));
    validate_absolute_path(&pixi_home).map_err(AppError::from)?;
    let data_dir = request.data_home.join("pixi-eden");
    let config_dir = request.config_home.join("pixi-eden");
    let state_dir = match request.home_mode {
        StateHomeMode::Local => request.state_home.join("pixi-eden"),
        StateHomeMode::Nfs => request
            .state_home
            .join("pixi-eden-nfs/machines")
            .join(&request.machine_id),
    };
    let command_bin = request.bin_home.clone();
    Ok(InstallPaths {
        binary_path: data_dir.join("bin/pixi-eden"),
        launcher_path: command_bin.join("pixi-eden"),
        runtime_path: config_dir.join("runtime.json"),
        pixi_path: pixi_home.join("bin/pixi"),
        direnv_path: pixi_home.join("bin/direnv"),
        state_file: state_dir.join("state.json"),
        shared_release_root: match request.home_mode {
            StateHomeMode::Nfs => Some(request.state_home.join("pixi-eden-nfs")),
            StateHomeMode::Local => None,
        },
        cache_dir: data_dir.join("cache"),
        account_home,
        data_dir,
        config_dir,
        state_dir,
        pixi_home,
        command_bin,
    })
}

fn install_transaction(
    paths: &InstallPaths,
    existing: &Option<State>,
    payload: InstallTransactionPayload<'_>,
) -> InstallTransaction {
    let originals = existing.as_ref().map(|state| {
        let mut values = vec![
            Some(state.binary.sha256.clone()),
            Some(state.runtime_artifact.sha256.clone()),
            Some(state.pixi.sha256.clone()),
            Some(state.direnv.sha256.clone()),
            Some(
                eden_core::state::sha256_file(&paths.state_file)
                    .expect("existing state file is verified"),
            ),
        ];
        if payload.include_launcher {
            values.insert(1, Some(state.launcher.sha256.clone()));
        }
        values
    });
    let mut replacements = vec![
        sha256_bytes(payload.cli),
        sha256_bytes(payload.runtime),
        sha256_bytes(payload.pixi),
        sha256_bytes(payload.direnv),
        sha256_bytes(payload.state),
    ];
    let mut paths_to_write = vec![
        &paths.binary_path,
        &paths.runtime_path,
        &paths.pixi_path,
        &paths.direnv_path,
        &paths.state_file,
    ];
    if payload.include_launcher {
        replacements.insert(1, sha256_bytes(payload.cli));
        paths_to_write.insert(1, &paths.launcher_path);
    }
    let entries = paths_to_write
        .into_iter()
        .enumerate()
        .map(|(index, path)| InstallTransactionEntry {
            path: path.clone(),
            backup: append_suffix(path, ".bak"),
            original_sha256: originals.as_ref().and_then(|hashes| hashes[index].clone()),
            replacement_sha256: replacements[index].clone(),
        })
        .collect();
    InstallTransaction {
        version: 1,
        action: if existing.is_some() {
            "initialize"
        } else {
            "fresh"
        }
        .to_owned(),
        state_dir: paths.state_dir.clone(),
        entries,
    }
}

fn recover_install_transaction(paths: &InstallPaths) -> AppResult {
    let finalized_path = paths.state_dir.join(FINALIZED_TRANSACTION_NAME);
    let transaction_path = paths.state_dir.join(TRANSACTION_NAME);
    if finalized_path.exists() || fs::symlink_metadata(&finalized_path).is_ok() {
        let transaction = load_install_transaction(&finalized_path, paths)?;
        recover_finalized_transaction(&transaction)?;
        remove_transaction_file(&transaction_path)?;
        remove_transaction_file(&finalized_path)?;
        return Ok(());
    }
    if !transaction_path.exists() && fs::symlink_metadata(&transaction_path).is_err() {
        return Ok(());
    }
    let transaction = load_install_transaction(&transaction_path, paths)?;
    for entry in &transaction.entries {
        match &entry.original_sha256 {
            Some(original) => recover_existing_entry(entry, original)?,
            None => recover_fresh_entry(entry)?,
        }
    }
    remove_transaction_file(&transaction_path)
}

fn load_install_transaction(
    transaction_path: &Path,
    paths: &InstallPaths,
) -> AppResult<InstallTransaction> {
    validate_owned_regular_file(transaction_path).map_err(AppError::from)?;
    let serialized = fs::read(transaction_path).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not read install transaction {}: {error}",
                transaction_path.display()
            ),
        )
    })?;
    let transaction: InstallTransaction = serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid install transaction: {error}"),
        )
    })?;
    if transaction.version != 1
        || transaction.state_dir != paths.state_dir
        || !matches!(transaction.action.as_str(), "fresh" | "initialize")
        || !matches!(transaction.entries.len(), 5 | 6)
    {
        return Err(AppError::new(
            ErrorKind::User,
            "install transaction identity is invalid",
        ));
    }
    for entry in &transaction.entries {
        validate_transaction_entry(entry, paths)?;
    }
    Ok(transaction)
}

fn finalize_install_transaction(paths: &InstallPaths) -> AppResult {
    let transaction_path = paths.state_dir.join(TRANSACTION_NAME);
    let finalized_path = paths.state_dir.join(FINALIZED_TRANSACTION_NAME);
    let transaction = load_install_transaction(&transaction_path, paths)?;
    let serialized = serde_json::to_vec_pretty(&transaction).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode finalized install transaction: {error}"),
        )
    })?;
    atomic_write(AtomicWrite::new(&finalized_path, &serialized, 0o600)).map_err(AppError::from)?;
    recover_finalized_transaction(&transaction)?;
    remove_transaction_file(&transaction_path)?;
    remove_transaction_file(&finalized_path)
}

fn recover_finalized_transaction(transaction: &InstallTransaction) -> AppResult {
    for entry in &transaction.entries {
        let replacement = eden_core::state::sha256_file(&entry.path).map_err(AppError::from)?;
        if replacement != entry.replacement_sha256 {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "finalized install artifact changed: {}",
                    entry.path.display()
                ),
            ));
        }
        if entry.backup.exists() || fs::symlink_metadata(&entry.backup).is_ok() {
            let original = entry.original_sha256.as_deref().ok_or_else(|| {
                AppError::new(
                    ErrorKind::User,
                    format!(
                        "fresh finalized transaction unexpectedly has a backup: {}",
                        entry.backup.display()
                    ),
                )
            })?;
            remove_verified_regular(&entry.backup, original).map_err(AppError::from)?;
        }
    }
    Ok(())
}

fn remove_transaction_file(path: &Path) -> AppResult {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let hash = eden_core::state::sha256_file(path).map_err(AppError::from)?;
    remove_verified_regular(path, &hash).map_err(AppError::from)
}

fn validate_transaction_entry(entry: &InstallTransactionEntry, paths: &InstallPaths) -> AppResult {
    let roots = [
        &paths.data_dir,
        &paths.config_dir,
        &paths.state_dir,
        &paths.pixi_home,
        &paths.command_bin,
    ];
    if !roots.iter().any(|root| entry.path.starts_with(root))
        || !roots.iter().any(|root| entry.backup.starts_with(root))
        || append_suffix(&entry.path, ".bak") != entry.backup
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "install transaction path is outside managed roots: {}",
                entry.path.display()
            ),
        ));
    }
    if entry.replacement_sha256.len() != 64
        || entry
            .original_sha256
            .as_deref()
            .is_some_and(|hash| hash.len() != 64)
    {
        return Err(AppError::new(
            ErrorKind::User,
            "install transaction contains malformed hashes",
        ));
    }
    Ok(())
}

fn recover_existing_entry(entry: &InstallTransactionEntry, original: &str) -> AppResult {
    if entry.backup.exists() || fs::symlink_metadata(&entry.backup).is_ok() {
        restore_verified_backup(
            &entry.path,
            &entry.backup,
            original,
            Some(&entry.replacement_sha256),
        )
        .map_err(AppError::from)
    } else if entry.path.exists() {
        let actual = eden_core::state::sha256_file(&entry.path).map_err(AppError::from)?;
        if actual == original {
            Ok(())
        } else {
            Err(AppError::new(
                ErrorKind::User,
                format!(
                    "cannot safely recover replaced artifact without backup: {}",
                    entry.path.display()
                ),
            ))
        }
    } else {
        Err(AppError::new(
            ErrorKind::User,
            format!(
                "cannot safely recover missing artifact and backup: {}",
                entry.path.display()
            ),
        ))
    }
}

fn recover_fresh_entry(entry: &InstallTransactionEntry) -> AppResult {
    if !entry.path.exists() && fs::symlink_metadata(&entry.path).is_err() {
        return Ok(());
    }
    remove_verified_regular(&entry.path, &entry.replacement_sha256).map_err(AppError::from)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn select_install_action(args: &InstallArgs, paths: &InstallPaths) -> AppResult<InstallAction> {
    let exists = paths.state_file.exists() || fs::symlink_metadata(&paths.state_file).is_ok();
    if !exists {
        if args.reinstall_mode.is_some() || args.confirm_initialize {
            return Err(AppError::usage(
                "reinstall options require an existing Rust installation",
            ));
        }
        return Ok(InstallAction::Fresh);
    }

    let selected = match args.reinstall_mode {
        Some(mode) => mode,
        None if args.yes => {
            return Err(AppError::usage(
                "--yes alone does not choose merge or initialize for reinstall",
            ));
        }
        None if io::stdin().is_terminal() && io::stderr().is_terminal() => {
            choose_reinstall_mode(io::stdin().lock(), io::stderr())?
        }
        None => {
            return Err(AppError::usage(
                "reinstall requires --reinstall-mode merge or initialize",
            ));
        }
    };
    match selected {
        ReinstallMode::Merge => Ok(InstallAction::Merge),
        ReinstallMode::Initialize if args.confirm_initialize => Ok(InstallAction::Initialize),
        ReinstallMode::Initialize if io::stdin().is_terminal() && io::stderr().is_terminal() => {
            confirm_initialize(io::stdin().lock(), io::stderr())?;
            Ok(InstallAction::Initialize)
        }
        ReinstallMode::Initialize => Err(AppError::usage(
            "initialize reinstall requires --confirm-initialize in non-interactive mode",
        )),
    }
}

fn choose_reinstall_mode(
    mut input: impl BufRead,
    mut output: impl Write,
) -> AppResult<ReinstallMode> {
    write!(
        output,
        "[pixi-eden] Existing Rust state found. Choose merge / initialize / cancel: "
    )
    .and_then(|()| output.flush())
    .map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not write reinstall prompt: {error}"),
        )
    })?;
    let mut choice = String::new();
    input.read_line(&mut choice).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not read reinstall choice: {error}"),
        )
    })?;
    match choice.trim().to_ascii_lowercase().as_str() {
        "merge" | "m" => Ok(ReinstallMode::Merge),
        "initialize" | "init" | "i" => Ok(ReinstallMode::Initialize),
        "cancel" | "c" => Err(AppError::new(ErrorKind::User, "reinstall was cancelled")),
        _ => Err(AppError::usage(
            "reinstall choice must be merge, initialize, or cancel",
        )),
    }
}

fn confirm_initialize(mut input: impl BufRead, mut output: impl Write) -> AppResult {
    write!(
        output,
        "[pixi-eden] Initialize atomically replaces verified managed artifacts using rollback backups. Continue? [y/N] "
    )
    .and_then(|()| output.flush())
    .map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not write initialize prompt: {error}"),
        )
    })?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not read initialize confirmation: {error}"),
        )
    })?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(AppError::new(
            ErrorKind::User,
            "initialize reinstall was cancelled",
        ))
    }
}

fn validate_reinstall_identity(
    request: &InstallRequest,
    paths: &InstallPaths,
    state: &State,
) -> AppResult {
    let checks = [
        (
            state.account_home.as_path(),
            paths.account_home.as_path(),
            "account home",
        ),
        (
            state.data_dir.as_path(),
            paths.data_dir.as_path(),
            "data directory",
        ),
        (
            state.config_dir.as_path(),
            paths.config_dir.as_path(),
            "config directory",
        ),
        (
            state.state_dir.as_path(),
            paths.state_dir.as_path(),
            "state directory",
        ),
        (
            state.pixi_home.as_path(),
            paths.pixi_home.as_path(),
            "Pixi home",
        ),
    ];
    for (saved, requested, label) in checks {
        if saved != requested {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "cannot change {label} during reinstall: {} != {}",
                    saved.display(),
                    requested.display()
                ),
            ));
        }
    }
    if state.machine_id != request.machine_id {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "cannot change machine ID during reinstall: {} != {}",
                state.machine_id, request.machine_id
            ),
        ));
    }
    if state.home_mode != request.home_mode {
        return Err(AppError::new(
            ErrorKind::User,
            "cannot change home mode during reinstall",
        ));
    }
    Ok(())
}

fn extract_pixi(archive: &[u8]) -> AppResult<Vec<u8>> {
    let decoder = GzDecoder::new(archive);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive.entries().map_err(|error| {
        AppError::new(
            ErrorKind::External,
            format!("could not read Pixi archive: {error}"),
        )
    })?;
    let mut pixi = None;
    for entry in entries {
        let mut entry = entry.map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not read Pixi archive entry: {error}"),
            )
        })?;
        let path = entry.path().map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not read Pixi archive path: {error}"),
            )
        })?;
        if path.is_absolute()
            || path
                .components()
                .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
        {
            return Err(AppError::new(
                ErrorKind::External,
                format!("unsafe Pixi archive member: {}", path.display()),
            ));
        }
        if entry.header().entry_type() != EntryType::Regular {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "Pixi archive contains a non-regular member: {}",
                    path.display()
                ),
            ));
        }
        if path != Path::new("pixi") || pixi.is_some() {
            return Err(AppError::new(
                ErrorKind::External,
                format!(
                    "Pixi archive contains an unexpected member: {}",
                    path.display()
                ),
            ));
        }
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut contents).map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not read Pixi binary: {error}"),
            )
        })?;
        pixi = Some(contents);
    }
    pixi.ok_or_else(|| {
        AppError::new(
            ErrorKind::External,
            "Pixi archive does not contain the pixi binary",
        )
    })
}

fn artifact(path: &Path, contents: &[u8]) -> Artifact {
    Artifact {
        path: path.to_path_buf(),
        sha256: sha256_bytes(contents),
        owner_uid: current_uid(),
    }
}

fn verify_sha256(label: &str, contents: &[u8], expected: &str) -> AppResult {
    let actual = sha256_bytes(contents);
    if actual != expected {
        return Err(AppError::new(
            ErrorKind::External,
            format!("{label} checksum mismatch: expected {expected}, found {actual}"),
        ));
    }
    Ok(())
}

fn sha256_bytes(contents: &[u8]) -> String {
    format!("{:x}", Sha256::digest(contents))
}

fn environment_path(name: &str, default: Option<&Path>) -> AppResult<PathBuf> {
    let value = match env::var_os(name) {
        Some(value) => PathBuf::from(value),
        None => default
            .map(Path::to_path_buf)
            .ok_or_else(|| AppError::new(ErrorKind::User, format!("{name} is not set")))?,
    };
    validate_absolute_path(&value).map_err(AppError::from)?;
    Ok(value)
}

fn resolve_machine_id(requested: Option<&str>) -> AppResult<String> {
    let machine_id = if let Some(value) = requested {
        value.to_owned()
    } else if let Ok(value) = fs::read_to_string("/etc/machine-id") {
        let value = value.trim();
        if value.is_empty() {
            eden_core::state::fallback_machine_id().ok_or_else(|| {
                AppError::usage("set --machine-id because no stable host identity is available")
            })?
        } else {
            value.to_owned()
        }
    } else {
        eden_core::state::fallback_machine_id().ok_or_else(|| {
            AppError::usage("set --machine-id because no stable host identity is available")
        })?
    };
    if !machine_id_is_safe(&machine_id) {
        return Err(AppError::usage(format!("unsafe machine ID: {machine_id}")));
    }
    Ok(machine_id)
}

fn warn_old_bash_installation(account_home: &Path, xdg_roots: &[(&str, PathBuf)]) {
    for (variable, fallback) in xdg_roots {
        let base = env::var_os(variable)
            .map(PathBuf::from)
            .unwrap_or_else(|| fallback.clone());
        let old = base.join("pixied");
        if old.exists() || fs::symlink_metadata(&old).is_ok() {
            eprintln!(
                "[pixi-eden] WARN old Bash installation detected at {}; it will not be changed",
                old.display()
            );
        }
    }
    let old_launcher = account_home.join(".local/bin/pixied");
    if old_launcher.exists() {
        eprintln!(
            "[pixi-eden] WARN old Bash launcher remains at {}; install pixi-eden under a separate name",
            old_launcher.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use tar::{Builder, Header};

    struct FakeDownloader {
        responses: HashMap<&'static str, Vec<u8>>,
    }

    impl Downloader for FakeDownloader {
        fn fetch(&self, url: &str) -> AppResult<Vec<u8>> {
            self.responses.get(url).cloned().ok_or_else(|| {
                AppError::new(
                    ErrorKind::External,
                    format!("unexpected test download: {url}"),
                )
            })
        }
    }

    fn request(context: &TestContext) -> InstallRequest {
        InstallRequest {
            account_home: context.home().to_path_buf(),
            data_home: context.root().join("data"),
            config_home: context.root().join("config"),
            state_home: context.root().join("state"),
            machine_id: "test-machine".to_owned(),
            pixi_home: None,
            bin_home: context.root().join("bin-home"),
            home_mode: StateHomeMode::Local,
            local_home: context.home().to_path_buf(),
        }
    }

    fn pixi_archive(contents: &[u8], name: &Path) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        {
            let mut archive = Builder::new(&mut encoder);
            let mut header = Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_entry_type(EntryType::Regular);
            if name
                .components()
                .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
            {
                header.set_path("pixi").unwrap();
                let unsafe_name = name.to_str().unwrap().as_bytes();
                header.as_mut_bytes()[..unsafe_name.len()].copy_from_slice(unsafe_name);
                header.as_mut_bytes()[unsafe_name.len()] = 0;
                header.set_cksum();
                archive.append(&header, contents).unwrap();
            } else {
                header.set_cksum();
                archive.append_data(&mut header, name, contents).unwrap();
            }
            archive.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    fn fake_spec(pixi: &[u8], direnv: &[u8]) -> DependencySpec {
        DependencySpec {
            pixi_url: "test://pixi",
            pixi_sha256: sha256_bytes(pixi),
            direnv_url: "test://direnv",
            direnv_sha256: sha256_bytes(direnv),
        }
    }

    #[test]
    fn installs_verified_dependencies_without_touching_host_pixi_home() {
        let context = TestContext::new();
        let host_pixi_home = context.root().join("host-pixi");
        std::fs::create_dir(&host_pixi_home).unwrap();
        std::fs::write(host_pixi_home.join("keep"), b"host").unwrap();
        let pixi_binary = b"fake-pixi";
        let direnv_binary = b"fake-direnv";
        let archive = pixi_archive(pixi_binary, Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive.clone()),
                ("test://direnv", direnv_binary.to_vec()),
            ]),
        };

        install_with(
            &request(&context),
            &downloader,
            fake_spec(&archive, direnv_binary),
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap();

        let paths = resolve_paths(&request(&context)).unwrap();
        assert_eq!(fs::read(paths.pixi_path).unwrap(), pixi_binary);
        assert_eq!(fs::read(paths.direnv_path).unwrap(), direnv_binary);
        assert_eq!(fs::read(paths.launcher_path).unwrap(), b"pixi-eden-cli");
        assert_eq!(fs::read(host_pixi_home.join("keep")).unwrap(), b"host");
        eden_core::state::load(&paths.state_file, &paths.state_dir).unwrap();
    }

    #[test]
    fn nfs_paths_separate_account_state_from_local_payload() {
        let context = TestContext::new();
        let mut request = request(&context);
        let local_home = context.root().join("local-home");
        std::fs::create_dir(&local_home).unwrap();
        request.home_mode = StateHomeMode::Nfs;
        request.local_home = local_home.clone();
        request.data_home = local_home.join(".local/share");
        request.config_home = local_home.join(".local/config");
        request.state_home = context.home().join(".local/state");

        let paths = resolve_paths(&request).unwrap();

        assert_eq!(
            paths.state_dir,
            context
                .home()
                .join(".local/state/pixi-eden-nfs/machines/test-machine")
        );
        assert!(paths.data_dir.starts_with(&local_home));
        assert!(paths.config_dir.starts_with(&local_home));
        assert!(!paths.data_dir.starts_with(context.home()));
    }

    #[test]
    fn nfs_merge_accepts_unchanged_install_identity() {
        let context = TestContext::new();
        let local_home = context.root().join("local-home");
        std::fs::create_dir(&local_home).unwrap();
        let mut request = request(&context);
        request.home_mode = StateHomeMode::Nfs;
        request.local_home = local_home.clone();
        request.data_home = local_home.join(".local/share");
        request.config_home = local_home.join(".local/config");
        request.state_home = context.home().join(".local/state");
        let archive = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let spec = fake_spec(&archive, b"fake-direnv");

        install_with(
            &request,
            &downloader,
            spec.clone(),
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap();
        let merged = install_with(
            &request,
            &downloader,
            spec,
            b"pixi-eden-cli",
            InstallAction::Merge,
        )
        .unwrap();

        assert!(merged.contains("merge kept all managed artifacts"));
    }

    #[test]
    fn checksum_mismatch_has_no_managed_file_effect() {
        let context = TestContext::new();
        let archive = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let mut spec = fake_spec(b"wrong-archive", b"fake-direnv");

        let error = install_with(
            &request(&context),
            &downloader,
            spec.clone(),
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"));
        assert!(!request(&context).data_home.join("pixi-eden").exists());
        spec.pixi_sha256 = sha256_bytes(downloader.responses.get("test://pixi").unwrap());
        assert!(extract_pixi(downloader.responses.get("test://pixi").unwrap()).is_ok());
    }

    #[test]
    fn unsafe_archive_member_is_rejected_before_installation() {
        let context = TestContext::new();
        let archive = pixi_archive(b"fake-pixi", Path::new("../pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let error = install_with(
            &request(&context),
            &downloader,
            fake_spec(&archive, b"fake-direnv"),
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap_err();

        assert!(error.to_string().contains("unsafe Pixi archive member"));
        assert!(!request(&context).data_home.join("pixi-eden").exists());
    }

    #[test]
    fn existing_managed_artifact_is_never_replaced() {
        let context = TestContext::new();
        let request = request(&context);
        let paths = resolve_paths(&request).unwrap();
        ensure_owned_directory(&paths.data_dir).unwrap();
        ensure_owned_directory(paths.binary_path.parent().unwrap()).unwrap();
        fs::write(&paths.binary_path, b"existing").unwrap();
        let archive = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", archive.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };

        assert!(
            install_with(
                &request,
                &downloader,
                fake_spec(&archive, b"fake-direnv"),
                b"pixi-eden-cli",
                InstallAction::Fresh,
            )
            .is_err()
        );
        assert_eq!(fs::read(paths.binary_path).unwrap(), b"existing");
    }

    #[test]
    fn interactive_reinstall_choices_are_explicit() {
        let mut output = Vec::new();
        assert_eq!(
            choose_reinstall_mode(b"merge\n".as_slice(), &mut output).unwrap(),
            ReinstallMode::Merge
        );
        assert!(choose_reinstall_mode(b"cancel\n".as_slice(), &mut Vec::new()).is_err());
        assert!(choose_reinstall_mode(b"unknown\n".as_slice(), &mut Vec::new()).is_err());

        confirm_initialize(b"yes\n".as_slice(), &mut Vec::new()).unwrap();
        assert!(confirm_initialize(b"no\n".as_slice(), &mut Vec::new()).is_err());
    }

    #[test]
    fn non_interactive_reinstall_requires_explicit_mode_and_initialize_confirmation() {
        let context = TestContext::new();
        let request = request(&context);
        let paths = resolve_paths(&request).unwrap();
        std::fs::create_dir_all(paths.state_file.parent().unwrap()).unwrap();
        std::fs::write(&paths.state_file, b"{}").unwrap();
        let base = InstallArgs {
            home_mode: Some(HomeMode::Local),
            local_home: None,
            machine_id: Some(request.machine_id.clone()),
            pixi_home: None,
            yes: true,
            reinstall_mode: None,
            force_stale_lease: None,
            confirm_initialize: false,
        };

        assert!(
            select_install_action(&base, &paths)
                .unwrap_err()
                .to_string()
                .contains("--yes alone")
        );
        let initialize = InstallArgs {
            reinstall_mode: Some(ReinstallMode::Initialize),
            ..base
        };
        assert!(
            select_install_action(&initialize, &paths)
                .unwrap_err()
                .to_string()
                .contains("--confirm-initialize")
        );
        let confirmed = InstallArgs {
            confirm_initialize: true,
            ..initialize
        };
        assert_eq!(
            select_install_action(&confirmed, &paths).unwrap(),
            InstallAction::Initialize
        );
    }

    #[test]
    fn merge_validates_and_keeps_existing_installation() {
        let context = TestContext::new();
        let request = request(&context);
        let pixi = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", pixi.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let spec = fake_spec(&pixi, b"fake-direnv");
        install_with(
            &request,
            &downloader,
            spec.clone(),
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap();
        let paths = resolve_paths(&request).unwrap();
        let before = fs::read(&paths.state_file).unwrap();

        let result = install_with(
            &request,
            &FakeDownloader {
                responses: HashMap::new(),
            },
            DependencySpec {
                pixi_url: "unused://pixi",
                pixi_sha256: "unused".to_owned(),
                direnv_url: "unused://direnv",
                direnv_sha256: "unused".to_owned(),
            },
            b"replacement-cli",
            InstallAction::Merge,
        )
        .unwrap();

        assert!(result.contains("merge kept all managed artifacts"));
        assert_eq!(fs::read(paths.state_file).unwrap(), before);
    }

    #[test]
    fn initialize_replaces_verified_artifacts_and_increments_generation() {
        let context = TestContext::new();
        let request = request(&context);
        let pixi = pixi_archive(b"#!/bin/sh\nprintf '[]\\n'\n", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", pixi.clone()),
                ("test://direnv", b"direnv-v2".to_vec()),
            ]),
        };
        let spec = fake_spec(&pixi, b"direnv-v2");
        install_with(
            &request,
            &downloader,
            spec.clone(),
            b"pixi-eden-v1",
            InstallAction::Fresh,
        )
        .unwrap();
        let paths = resolve_paths(&request).unwrap();
        let state_before = eden_core::state::load(&paths.state_file, &paths.state_dir).unwrap();

        install_with(
            &request,
            &downloader,
            spec.clone(),
            b"pixi-eden-v2",
            InstallAction::Initialize,
        )
        .unwrap();

        let state_after = eden_core::state::load(&paths.state_file, &paths.state_dir).unwrap();
        assert_eq!(state_after.generation, state_before.generation + 1);
        assert_eq!(fs::read(&paths.binary_path).unwrap(), b"pixi-eden-v2");
        assert!(!paths.binary_path.with_extension("bak").exists());
        let mut state_backup = paths.state_file.clone().into_os_string();
        state_backup.push(".bak");
        assert!(!PathBuf::from(state_backup).exists());
        assert!(!paths.state_dir.join(TRANSACTION_NAME).exists());
        assert!(!paths.state_dir.join(FINALIZED_TRANSACTION_NAME).exists());
        install_with(
            &request,
            &downloader,
            spec,
            b"pixi-eden-v3",
            InstallAction::Initialize,
        )
        .unwrap();
        let state_after_second =
            eden_core::state::load(&paths.state_file, &paths.state_dir).unwrap();
        assert_eq!(state_after_second.generation, state_after.generation + 1);
    }

    #[test]
    fn initialize_refuses_a_live_runtime_lease() {
        let context = TestContext::new();
        let request = request(&context);
        let pixi = pixi_archive(b"#!/bin/sh\nprintf '[]\\n'\n", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", pixi.clone()),
                ("test://direnv", b"direnv-v1".to_vec()),
            ]),
        };
        let spec = fake_spec(&pixi, b"direnv-v1");
        install_with(
            &request,
            &downloader,
            spec.clone(),
            b"pixi-eden-v1",
            InstallAction::Fresh,
        )
        .unwrap();
        let paths = resolve_paths(&request).unwrap();
        let lease_dir = ensure_owned_directory(&paths.state_dir.join("leases")).unwrap();
        let registry = LeaseRegistry::new(lease_dir, &request.machine_id, 1).unwrap();
        let lease = registry.acquire(eden_core::lease::LeaseKind::Run).unwrap();
        let before = fs::read(&paths.binary_path).unwrap();

        assert!(
            install_with(
                &request,
                &downloader,
                spec,
                b"pixi-eden-v2",
                InstallAction::Initialize,
            )
            .is_err()
        );
        assert_eq!(fs::read(paths.binary_path).unwrap(), before);
        lease.release().unwrap();
    }

    #[test]
    fn explicit_stale_lease_recovery_removes_only_the_requested_lease() {
        let context = TestContext::new();
        let lease_dir = ensure_owned_directory(&context.root().join("leases")).unwrap();
        let registry = LeaseRegistry::new(&lease_dir, "test-machine", 1).unwrap();
        let stale = registry
            .acquire(eden_core::lease::LeaseKind::Shell)
            .unwrap();
        let stale_id = stale.record().lease_id.clone();
        let stale_path = lease_dir.join(format!("{stale_id}.json"));
        let mut stale_record = stale.record().clone();
        stale_record.pid = 999_999_999;
        stale_record.process_start_ticks = 1;
        std::fs::write(&stale_path, serde_json::to_vec(&stale_record).unwrap()).unwrap();
        std::mem::forget(stale);
        let other = registry
            .acquire(eden_core::lease::LeaseKind::Shell)
            .unwrap();
        let other_id = other.record().lease_id.clone();
        let other_path = lease_dir.join(format!("{other_id}.json"));
        let mut other_record = other.record().clone();
        other_record.pid = 999_999_998;
        other_record.process_start_ticks = 1;
        std::fs::write(&other_path, serde_json::to_vec(&other_record).unwrap()).unwrap();
        std::mem::forget(other);

        crate::uninstall::recover_requested_lease(Some(&stale_id), true, &registry).unwrap();

        let remaining = registry.list().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].lease_id, other_id);
    }

    #[test]
    fn install_transaction_recovers_a_crashed_fresh_commit() {
        let context = TestContext::new();
        let request = request(&context);
        let pixi = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", pixi.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        install_with(
            &request,
            &downloader,
            fake_spec(&pixi, b"fake-direnv"),
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap();
        let paths = resolve_paths(&request).unwrap();
        let cli = fs::read(&paths.binary_path).unwrap();
        let runtime = fs::read(&paths.runtime_path).unwrap();
        let pixi = fs::read(&paths.pixi_path).unwrap();
        let direnv = fs::read(&paths.direnv_path).unwrap();
        let state_bytes = fs::read(&paths.state_file).unwrap();
        let transaction = install_transaction(
            &paths,
            &None,
            InstallTransactionPayload {
                state: &state_bytes,
                runtime: &runtime,
                cli: &cli,
                pixi: &pixi,
                direnv: &direnv,
                include_launcher: true,
            },
        );
        let serialized = serde_json::to_vec(&transaction).unwrap();
        atomic_write(AtomicWrite::new(
            &paths.state_dir.join(TRANSACTION_NAME),
            &serialized,
            0o600,
        ))
        .unwrap();

        recover_install_transaction(&paths).unwrap();

        for path in [
            paths.binary_path,
            paths.runtime_path,
            paths.pixi_path,
            paths.direnv_path,
            paths.launcher_path,
            paths.state_file,
        ] {
            assert!(!path.exists());
        }
        assert!(!paths.state_dir.join(TRANSACTION_NAME).exists());
    }

    #[test]
    fn destructive_management_refuses_existing_global_exposures() {
        let context = TestContext::new();
        let request = request(&context);
        let pixi = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", pixi.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        install_with(
            &request,
            &downloader,
            fake_spec(&pixi, b"fake-direnv"),
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap();
        let paths = resolve_paths(&request).unwrap();
        let state = eden_core::state::load(&paths.state_file, &paths.state_dir).unwrap();
        std::fs::write(
            &state.pixi.path,
            b"#!/bin/sh\nprintf '%s\\n' '[{\"name\":\"build-env\",\"exposed\":[{\"exposed_name\":\"tool\",\"executable\":\"tool\"}]}]'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&state.pixi.path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&state.pixi.path, permissions).unwrap();

        assert!(
            ensure_no_global_exposures(&state)
                .unwrap_err()
                .to_string()
                .contains("remove PixiEden exposures")
        );
        std::fs::write(&state.pixi.path, b"#!/bin/sh\nprintf '[]\\n'\n").unwrap();
        let mut permissions = std::fs::metadata(&state.pixi.path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&state.pixi.path, permissions).unwrap();
        ensure_no_global_exposures(&state).unwrap();
    }

    #[test]
    fn rejected_initialize_clears_its_deleting_marker() {
        let context = TestContext::new();
        let request = request(&context);
        let flag = context.root().join("has-exposure");
        let pixi_script = format!(
            "#!/bin/sh\nif [ -f '{}' ]; then printf '%s\\n' '[{{\"name\":\"build-env\",\"exposed\":[{{\"exposed_name\":\"tool\",\"executable\":\"tool\"}}]}}]'; else printf '[]\\n'; fi\n",
            flag.display()
        );
        let pixi = pixi_archive(pixi_script.as_bytes(), Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", pixi.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let spec = fake_spec(&pixi, b"fake-direnv");
        install_with(
            &request,
            &downloader,
            spec.clone(),
            b"pixi-eden-v1",
            InstallAction::Fresh,
        )
        .unwrap();
        std::fs::write(flag, b"enabled").unwrap();
        let paths = resolve_paths(&request).unwrap();

        assert!(
            install_with(
                &request,
                &downloader,
                spec,
                b"pixi-eden-v2",
                InstallAction::Initialize,
            )
            .is_err()
        );
        assert!(!paths.state_dir.join("leases/.deleting.json").exists());
    }

    #[test]
    fn fresh_local_install_reuses_matching_launcher_from_release_installer_and_refuses_unrelated() {
        let context = TestContext::new();
        let request = request(&context);
        let paths = resolve_paths(&request).unwrap();
        let pixi = pixi_archive(b"fake-pixi", Path::new("pixi"));
        let downloader = FakeDownloader {
            responses: HashMap::from([
                ("test://pixi", pixi.clone()),
                ("test://direnv", b"fake-direnv".to_vec()),
            ]),
        };
        let spec = fake_spec(&pixi, b"fake-direnv");
        fs::create_dir_all(paths.launcher_path.parent().unwrap()).unwrap();
        fs::write(&paths.launcher_path, b"unrelated-binary").unwrap();

        assert!(
            install_with(
                &request,
                &downloader,
                spec.clone(),
                b"pixi-eden-cli",
                InstallAction::Fresh,
            )
            .is_err()
        );
        assert_eq!(fs::read(&paths.launcher_path).unwrap(), b"unrelated-binary");

        fs::write(&paths.launcher_path, b"pixi-eden-cli").unwrap();
        install_with(
            &request,
            &downloader,
            spec,
            b"pixi-eden-cli",
            InstallAction::Fresh,
        )
        .unwrap();
        assert_eq!(fs::read(&paths.launcher_path).unwrap(), b"pixi-eden-cli");
        assert_eq!(fs::read(&paths.binary_path).unwrap(), b"pixi-eden-cli");
    }
}
