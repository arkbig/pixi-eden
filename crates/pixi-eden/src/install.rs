use crate::dependencies::{DIRENV_VERSION, Dependencies, Downloader, HttpDownloader, PIXI_VERSION};
use crate::operation::{Operation, exclusively, recover_requested_leases};
use crate::paths::{self, Installation};
use crate::transaction::{self, to_json};
use crate::{HomeModeArgument, InstallArgs, PROGRAM, ReinstallMode, nfs};
use eden_core::atomic::{AtomicWrite, atomic_write};
use eden_core::environment::{account_home, environment_directory, normalize_directory};
use eden_core::lease::LeaseRegistry;
use eden_core::machine::{MACHINE_ID_VARIABLE, detect_machine_id, machine_id_is_safe};
use eden_core::prompt::{ask, confirm, is_interactive, resolve_local_home};
use eden_core::safe_fs::{
    FilesystemKind, current_uid, filesystem_kind, forbids_execution, path_is_occupied,
    read_owned_file, try_path_is_occupied, validate_owned_directory,
};
use eden_core::state::{
    Artifact, HomeMode, ReleaseMetadata, STATE_VERSION, State, sha256_bytes, sha256_file,
};
use eden_core::{AppError, AppResult, ErrorKind, finish_with};
use serde::Serialize;
use std::env;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The program that is being installed.
struct Payload<'a> {
    version: &'a str,
    binary: &'a [u8],
}

/// Where one installation lives.
#[derive(Debug, Clone)]
struct Request {
    home_mode: HomeMode,
    machine_id: String,
    account_home: PathBuf,
    local_home: PathBuf,
    data_dir: PathBuf,
    config_dir: PathBuf,
    /// The Pixi home when it was chosen explicitly.
    pixi_home: Option<PathBuf>,
    command_bin: PathBuf,
    installation: Installation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Fresh,
    /// Update a verified installation.
    Merge,
    /// Replace every managed file, including changed and missing ones.
    Initialize,
}

/// The leases that the user allowed to be recovered.
#[derive(Debug, Clone, Copy, Default)]
struct LeaseRecovery<'a> {
    lease_ids: &'a [String],
    assume_yes: bool,
}

/// Resolved locations recorded for diagnosis and external tools.
#[derive(Debug, Serialize)]
struct RuntimeArtifact<'a> {
    home: &'a Path,
    pixi_home: &'a Path,
    command_bin: &'a Path,
    data_dir: &'a Path,
    config_dir: &'a Path,
    state_dir: &'a Path,
    cache_dir: PathBuf,
}

pub fn install(args: &InstallArgs) -> AppResult<String> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(AppError::new(
            ErrorKind::System,
            "PixiEden supports only x86_64 Linux",
        ));
    }
    paths::refuse_active_runtime("install")?;
    let request = Request::from_environment(args)?;
    let binary = fs::read("/proc/self/exe").map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read the running pixi-eden: {error}"),
        )
    })?;
    let payload = Payload {
        version: env!("CARGO_PKG_VERSION"),
        binary: &binary,
    };
    if let Some(release) = request.superseding_release(&payload)? {
        return Err(continue_with(&request, &payload, &release));
    }
    if request.installation.exists()? {
        let completed = exclusively(&request.installation, |_| {
            recover_interruption(&request, &payload)
        })?;
        if completed && args.reinstall_mode.is_none() {
            if let Some(message) = report_completed(&request, &payload)? {
                return Ok(message);
            }
        }
    }
    let action = select_action(args, &request.installation)?;
    if action == Action::Fresh {
        request.warn_about_shared_home();
    }
    install_with(
        &request,
        &payload,
        &Dependencies::pinned(),
        &HttpDownloader,
        action,
        LeaseRecovery {
            lease_ids: &args.force_stale_lease,
            assume_yes: args.yes,
        },
    )
}

impl Request {
    fn from_environment(args: &InstallArgs) -> AppResult<Self> {
        let account_home = validate_owned_directory(&account_home()?)?;
        let command_bin = environment_directory("XDG_BIN_HOME", account_home.join(".local/bin"))?;
        let local = paths::local_installation(&account_home)?;
        let shared_root = nfs::shared_root(&account_home);
        let machine_id = paths::resolve_machine_id(args.machine_id.as_deref())?;
        let pixi_home = args
            .pixi_home
            .as_deref()
            .map(|path| normalize_directory("--pixi-home", path))
            .transpose()?;
        let request = match args.home_mode.unwrap_or(HomeModeArgument::Local) {
            HomeModeArgument::Local => {
                if args.local_home.is_some() {
                    return Err(AppError::usage(
                        "--local-home is available only with --home-mode nfs",
                    ));
                }
                // A local installation would hide the shared one from every other host.
                if !local.exists()? && nfs::is_in_use(&shared_root)? {
                    return Err(AppError::new(
                        ErrorKind::User,
                        "this account home already uses NFS mode; run `pixi-eden install --home-mode nfs --local-home PATH`, or `pixi-eden uninstall` if an earlier install was interrupted",
                    ));
                }
                let directory = |variable, default| {
                    environment_directory(variable, account_home.join(default))
                        .map(|path| path.join("pixi-eden"))
                };
                Self {
                    home_mode: HomeMode::Local,
                    machine_id,
                    local_home: account_home.clone(),
                    data_dir: directory("XDG_DATA_HOME", ".local/share")?,
                    config_dir: directory("XDG_CONFIG_HOME", ".config")?,
                    pixi_home,
                    command_bin,
                    installation: local,
                    account_home,
                }
            }
            HomeModeArgument::Nfs => {
                let local_home = args.local_home.as_deref().ok_or_else(|| {
                    AppError::usage("--local-home is required with --home-mode nfs")
                })?;
                if local.exists()? {
                    return Err(AppError::new(
                        ErrorKind::User,
                        format!(
                            "PixiEden is installed in local mode at {}; run `pixi-eden uninstall` before using NFS mode",
                            local.state_dir.display()
                        ),
                    ));
                }
                let local_home = resolve_local_home(PROGRAM, &account_home, local_home, !args.yes)?;
                Self {
                    home_mode: HomeMode::Nfs,
                    installation: nfs::installation(&shared_root, &machine_id),
                    machine_id,
                    data_dir: local_home.join(".local/share/pixi-eden"),
                    config_dir: local_home.join(".config/pixi-eden"),
                    pixi_home,
                    command_bin,
                    local_home,
                    account_home,
                }
            }
        };
        paths::adopt_machine_id(&request.home_mode, &request.machine_id);
        request.require_usable_directories()?;
        Ok(request)
    }

    /// Refuse directories that would fail only after the download, or only in the runtime.
    fn require_usable_directories(&self) -> AppResult {
        let names = match self.home_mode {
            HomeMode::Local => ["HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME"],
            HomeMode::Nfs => ["--local-home", "--local-home", "--local-home", "HOME"],
        };
        let directories = names
            .into_iter()
            .zip([
                (&self.local_home, false),
                (&self.data_dir, true),
                (&self.config_dir, false),
                (&self.installation.state_dir, false),
            ])
            .chain([("XDG_BIN_HOME", (&self.command_bin, true))])
            .chain(
                self.pixi_home
                    .iter()
                    .map(|path| ("--pixi-home", (path, true))),
            );
        for (name, (path, holds_programs)) in directories {
            let refuse = |reason: String| {
                AppError::new(
                    ErrorKind::User,
                    format!(
                        "cannot use {}, which {name} selects: {reason}",
                        path.display()
                    ),
                )
            };
            if path.as_os_str().as_bytes().contains(&b':') {
                return Err(refuse("PATH cannot hold a colon".to_owned()));
            }
            // Missing directories are created below the closest existing one.
            let existing = path.ancestors().find(|ancestor| path_is_occupied(ancestor));
            if let Some(existing) = existing {
                validate_owned_directory(existing).map_err(|error| refuse(error.to_string()))?;
                if holds_programs && forbids_execution(existing)? {
                    return Err(refuse(
                        "its filesystem is mounted with noexec, so no program there can start"
                            .to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Point out that a home on NFS is probably shared, which local mode does not support.
    fn warn_about_shared_home(&self) {
        if self.home_mode == HomeMode::Local
            && matches!(filesystem_kind(&self.account_home), Ok(FilesystemKind::Nfs))
        {
            eprintln!(
                "[{PROGRAM}] WARN the home directory is on NFS; if other hosts share it, uninstall and use `--home-mode nfs --local-home PATH` instead"
            );
        }
    }

    fn superseding_release(&self, payload: &Payload<'_>) -> AppResult<Option<nfs::SharedRelease>> {
        match self.installation.shared_root() {
            Some(shared_root) => nfs::newer_release(shared_root, payload.version),
            None => Ok(None),
        }
    }

    fn launcher(&self) -> PathBuf {
        self.command_bin.join("pixi-eden")
    }

    /// Describe the installation that results from writing the given files.
    fn state(&self, existing: Option<&State>, files: &Files<'_>, version: &str) -> State {
        let artifact = |path: PathBuf, contents: &[u8]| Artifact {
            path,
            sha256: sha256_bytes(contents),
            owner_uid: current_uid(),
        };
        let pixi_home = self.resolved_pixi_home(existing);
        State {
            state_version: STATE_VERSION,
            machine_id: self.machine_id.clone(),
            home_mode: self.home_mode.clone(),
            account_home: self.account_home.clone(),
            local_home: self.local_home.clone(),
            data_dir: self.data_dir.clone(),
            config_dir: self.config_dir.clone(),
            state_dir: self.installation.state_dir.clone(),
            binary: artifact(self.data_dir.join("bin/pixi-eden"), files.binary),
            launcher: artifact(self.launcher(), files.binary),
            runtime_artifact: artifact(self.config_dir.join("runtime.json"), files.runtime),
            pixi: artifact(pixi_home.join("bin/pixi"), files.pixi),
            // Pixi replaces files in its own `bin` when a Global package provides the same command.
            direnv: artifact(self.data_dir.join("bin/direnv"), files.direnv),
            generation: existing.map_or(1, |state| state.generation + 1),
            release: ReleaseMetadata {
                shared_release_version: (self.home_mode == HomeMode::Nfs)
                    .then(|| version.to_owned()),
                local_payload_version: version.to_owned(),
            },
            managed_roots: vec![
                self.data_dir.clone(),
                self.config_dir.clone(),
                self.installation.state_dir.clone(),
                pixi_home.clone(),
                self.command_bin.clone(),
            ],
            pixi_home,
        }
    }

    fn resolved_pixi_home(&self, existing: Option<&State>) -> PathBuf {
        self.pixi_home
            .clone()
            .or_else(|| existing.map(|state| state.pixi_home.clone()))
            .unwrap_or_else(|| self.data_dir.join("pixi"))
    }

    fn runtime_artifact(&self, pixi_home: &Path) -> AppResult<Vec<u8>> {
        to_json(&RuntimeArtifact {
            home: &self.local_home,
            pixi_home,
            command_bin: &self.command_bin,
            data_dir: &self.data_dir,
            config_dir: &self.config_dir,
            state_dir: &self.installation.state_dir,
            cache_dir: self.data_dir.join("cache"),
        })
    }

    /// The ID under which this machine-local home is already installed, if it is another one.
    fn former_machine_id(&self) -> Option<String> {
        let shared_root = self.installation.shared_root()?;
        let runtime = read_owned_file(&self.config_dir.join("runtime.json")).ok()?;
        let runtime: serde_json::Value = serde_json::from_slice(&runtime).ok()?;
        let former = Installation::new(runtime.get("state_dir")?.as_str()?);
        let machine_id = former.state_dir.file_name()?.to_str()?;
        (former.shared_root() == Some(shared_root)
            && machine_id != self.machine_id
            && machine_id_is_safe(machine_id)
            && former.state_file().exists())
        .then(|| machine_id.to_owned())
    }

    /// A reinstall must not move an installation, because the old files would be orphaned.
    fn require_same_identity(&self, state: &State) -> AppResult {
        if state.home_mode != self.home_mode {
            return Err(AppError::new(
                ErrorKind::User,
                "cannot change the home mode of an existing installation; uninstall it first",
            ));
        }
        for (label, installed, requested) in [
            ("account home", &state.account_home, &self.account_home),
            ("local home", &state.local_home, &self.local_home),
            ("data directory", &state.data_dir, &self.data_dir),
            ("config directory", &state.config_dir, &self.config_dir),
            (
                "Pixi home",
                &state.pixi_home,
                &self.resolved_pixi_home(Some(state)),
            ),
            ("launcher", &state.launcher.path, &self.launcher()),
        ] {
            if installed != requested {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "cannot move the {label} of an existing installation from {} to {}; uninstall it first",
                        installed.display(),
                        requested.display()
                    ),
                ));
            }
        }
        if state.machine_id != self.machine_id {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "this installation belongs to machine {0}, not {1}; if the ID of this machine changed, add `--machine-id {0}`",
                    state.machine_id, self.machine_id
                ),
            ));
        }
        Ok(())
    }
}

/// The contents of every managed file except the state.
struct Files<'a> {
    binary: &'a [u8],
    runtime: &'a [u8],
    pixi: &'a [u8],
    direnv: &'a [u8],
}

/// Undo or finish what a crashed install left behind, returning whether it was finished.
fn recover_interruption(request: &Request, payload: &Payload<'_>) -> AppResult<bool> {
    let installation = &request.installation;
    if try_path_is_occupied(&installation.uninstall_file())? {
        return Err(AppError::new(
            ErrorKind::User,
            "an uninstall was interrupted; run `pixi-eden uninstall` again to finish it before installing",
        ));
    }
    let completed = transaction::recover(installation, Some(&sha256_bytes(payload.binary)))?;
    if try_path_is_occupied(&installation.lease_dir())? {
        // The generation is irrelevant for clearing the marker of a crashed operation.
        LeaseRegistry::new(installation.lease_dir(), &request.machine_id, 1)?
            .clear_abandoned_deletion()?;
    }
    Ok(completed)
}

/// Report a recovered install of this very program, which leaves nothing to do.
fn report_completed(request: &Request, payload: &Payload<'_>) -> AppResult<Option<String>> {
    let state = request.installation.load()?;
    if state.binary.sha256 != sha256_bytes(payload.binary) {
        return Ok(None);
    }
    request.require_same_identity(&state)?;
    Ok(Some(completion_message(&state)))
}

fn install_with(
    request: &Request,
    payload: &Payload<'_>,
    dependencies: &Dependencies,
    downloader: &impl Downloader,
    action: Action,
    recovery: LeaseRecovery<'_>,
) -> AppResult<String> {
    exclusively(&request.installation, |operation| {
        recover_interruption(request, payload)?;
        if request.superseding_release(payload)?.is_some() {
            return Err(AppError::new(
                ErrorKind::User,
                "another host published a newer release meanwhile; run the same command again",
            ));
        }
        let result = install_locked(
            request,
            payload,
            dependencies,
            downloader,
            action,
            recovery,
            operation,
        );
        if let (Err(_), Some(shared_root)) = (&result, request.installation.shared_root()) {
            // The release may have been published for this machine alone.
            let _ = nfs::remove_abandoned_releases(shared_root);
        }
        result
    })
}

fn install_locked(
    request: &Request,
    payload: &Payload<'_>,
    dependencies: &Dependencies,
    downloader: &impl Downloader,
    action: Action,
    recovery: LeaseRecovery<'_>,
    operation: &mut Operation<'_>,
) -> AppResult<String> {
    let installation = &request.installation;
    let existing = match action {
        Action::Fresh if try_path_is_occupied(&installation.state_file())? => {
            return Err(AppError::new(
                ErrorKind::User,
                "PixiEden was installed meanwhile; run the same command again",
            ));
        }
        Action::Fresh => None,
        Action::Merge => Some(installation.load()?),
        Action::Initialize => Some(installation.load_declared()?),
    };
    if let Some(state) = &existing {
        request.require_same_identity(state)?;
    }
    require_replaceable_files(request, payload, existing.as_ref(), action)?;
    // Fail before a long download when the runtime is in use, and check again before replacing.
    let registry = match &existing {
        Some(state) => {
            let registry = LeaseRegistry::new(
                operation.ensure(&installation.lease_dir())?,
                &state.machine_id,
                state.generation,
            )?;
            recover_requested_leases(&registry, recovery.lease_ids, recovery.assume_yes)?;
            registry.begin_deletion()?.finish()?;
            Some(registry)
        }
        None => None,
    };

    // The payload pins its dependencies, so a verified equal payload implies equal dependencies.
    let unchanged = existing.as_ref().filter(|state| {
        action == Action::Merge && state.binary.sha256 == sha256_bytes(payload.binary)
    });
    let (pixi, direnv) = match unchanged {
        Some(state) => (
            read_owned_file(&state.pixi.path)?,
            read_owned_file(&state.direnv.path)?,
        ),
        None => dependencies.fetch(downloader)?,
    };
    let runtime = request.runtime_artifact(&request.resolved_pixi_home(existing.as_ref()))?;
    let files = Files {
        binary: payload.binary,
        runtime: &runtime,
        pixi: &pixi,
        direnv: &direnv,
    };
    let state = request.state(existing.as_ref(), &files, payload.version);
    let mut writes = Vec::new();
    for (path, contents, mode) in [
        (&state.binary.path, files.binary, 0o755),
        (&state.launcher.path, files.binary, 0o755),
        (&state.runtime_artifact.path, files.runtime, 0o600),
        (&state.pixi.path, files.pixi, 0o755),
        (&state.direnv.path, files.direnv, 0o755),
    ] {
        if !is_current(path, contents, mode)? {
            writes.push(AtomicWrite::new(path, contents, mode));
        }
    }
    if writes.is_empty() && unchanged.is_some_and(|installed| installed.release == state.release) {
        return Ok(format!(
            "PixiEden {} is already up to date",
            payload.version
        ));
    }
    for root in &state.managed_roots {
        operation.ensure(root)?;
    }
    operation.ensure(&state.data_dir.join("cache"))?;
    for write in &writes {
        operation.ensure(write.path().parent().expect("managed files have a parent"))?;
    }
    // The download above may have taken long.
    operation.verify()?;
    if let Some(shared_root) = installation.shared_root() {
        nfs::publish(shared_root, payload.version, payload.binary)?;
    }
    let state_file = installation.state_file();
    let state_bytes = to_json(&state)?;
    writes.push(AtomicWrite::new(&state_file, &state_bytes, 0o600));
    let deletion = registry
        .map(|registry| registry.begin_deletion())
        .transpose()?;
    let result = transaction::commit(installation, &state.managed_roots, &writes, || {
        eden_core::state::load(&state_file, &installation.state_dir)?;
        Ok(())
    });
    let result = match deletion {
        Some(deletion) => finish_with(result, deletion.finish(), "clearing the deletion marker"),
        None => result,
    };
    result.map(|()| completion_message(&state))
}

/// Refuse to replace a file that neither PixiEden nor its installer wrote.
fn require_replaceable_files(
    request: &Request,
    payload: &Payload<'_>,
    existing: Option<&State>,
    action: Action,
) -> AppResult {
    if action == Action::Initialize {
        return Ok(());
    }
    if action == Action::Fresh {
        if let Some(machine_id) = request.former_machine_id() {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "{} is installed for machine {machine_id}, not {}; if the ID of this machine changed, add `--machine-id {machine_id}`",
                    request.local_home.display(),
                    request.machine_id
                ),
            ));
        }
        let pixi_home = request.resolved_pixi_home(None);
        for path in [
            request.data_dir.join("bin/pixi-eden"),
            request.config_dir.join("runtime.json"),
            pixi_home.join("bin/pixi"),
            request.data_dir.join("bin/direnv"),
        ] {
            if try_path_is_occupied(&path)? {
                return Err(refuse_overwrite(&path));
            }
        }
    }
    let launcher = request.launcher();
    if !try_path_is_occupied(&launcher)? {
        return Ok(());
    }
    let launcher_sha256 = sha256_file(&launcher)?;
    let is_known = launcher_sha256 == sha256_bytes(payload.binary)
        || existing.is_some_and(|state| state.launcher.sha256 == launcher_sha256)
        || match request.installation.shared_root() {
            Some(shared_root) => nfs::has_released(shared_root, &launcher_sha256)?,
            None => false,
        };
    if is_known {
        Ok(())
    } else {
        Err(refuse_overwrite(&launcher))
    }
}

fn refuse_overwrite(path: &Path) -> AppError {
    AppError::new(
        ErrorKind::User,
        format!(
            "refusing to overwrite a file that PixiEden did not install; move it away first: {}",
            path.display()
        ),
    )
}

/// Whether a file already has the wanted contents and owner permissions.
fn is_current(path: &Path, contents: &[u8], mode: u32) -> AppResult<bool> {
    if !try_path_is_occupied(path)? {
        return Ok(false);
    }
    let actual_mode = fs::symlink_metadata(path)
        .map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not inspect {}: {error}", path.display()),
            )
        })?
        .permissions()
        .mode();
    Ok(actual_mode & 0o700 == mode & 0o700 && read_owned_file(path)? == contents)
}

fn select_action(args: &InstallArgs, installation: &Installation) -> AppResult<Action> {
    if !try_path_is_occupied(&installation.state_file())? {
        if args.reinstall_mode.is_some()
            || args.confirm_initialize
            || !args.force_stale_lease.is_empty()
        {
            return Err(AppError::usage(
                "reinstall options require an existing installation",
            ));
        }
        return Ok(Action::Fresh);
    }
    let mode = match args.reinstall_mode {
        Some(mode) => mode,
        None if is_interactive() && !args.yes => parse_reinstall_mode(&ask(
            PROGRAM,
            "PixiEden is already installed. Update it (merge), replace every managed file (initialize), or cancel?",
        )?)?,
        None => {
            return Err(AppError::usage(
                "PixiEden is already installed; choose --reinstall-mode merge or initialize",
            ));
        }
    };
    if mode == ReinstallMode::Merge {
        return Ok(Action::Merge);
    }
    if !args.confirm_initialize {
        confirm(
            PROGRAM,
            "Replace every managed file, discarding local changes to them? Pixi Global packages are kept.",
            "--confirm-initialize",
        )?;
    }
    Ok(Action::Initialize)
}

fn parse_reinstall_mode(answer: &str) -> AppResult<ReinstallMode> {
    match answer {
        "merge" | "m" => Ok(ReinstallMode::Merge),
        "initialize" | "i" => Ok(ReinstallMode::Initialize),
        "" | "cancel" | "c" => Err(AppError::new(ErrorKind::User, "cancelled")),
        _ => Err(AppError::usage("answer merge, initialize, or cancel")),
    }
}

/// Continue this command with the newer release that another host published.
///
/// Returns only when the release could not be executed.
fn continue_with(
    request: &Request,
    payload: &Payload<'_>,
    release: &nfs::SharedRelease,
) -> AppError {
    // The newer program recognizes the launcher only while it is a published one, so an older
    // launcher written by `install.sh` is brought up to date here.
    let launcher = request.launcher();
    let updated = (|| -> AppResult {
        if try_path_is_occupied(&launcher)?
            && sha256_file(&launcher)? == sha256_bytes(payload.binary)
        {
            let binary = read_owned_file(&release.binary())?;
            atomic_write(AtomicWrite::new(&launcher, &binary, 0o755))?;
        }
        Ok(())
    })();
    if let Err(error) = updated {
        return error;
    }
    eprintln!(
        "[{PROGRAM}] continuing with the newer shared release {}",
        release.current_version
    );
    let error = Command::new(release.binary())
        .args(env::args_os().skip(1))
        .exec();
    AppError::new(
        ErrorKind::System,
        format!("could not execute {}: {error}", release.binary().display()),
    )
}

fn completion_message(state: &State) -> String {
    let mut message = format!(
        "Installed PixiEden {} with Pixi {PIXI_VERSION} and direnv {DIRENV_VERSION} at {}",
        state.release.local_payload_version,
        state.data_dir.display()
    );
    if state.home_mode == HomeMode::Nfs {
        let configured = env::var(MACHINE_ID_VARIABLE)
            .ok()
            .or_else(detect_machine_id);
        if configured.as_ref() != Some(&state.machine_id) {
            message.push_str(&format!(
                "\nOn this machine, set the machine ID before every pixi-eden command and before the hook in your shell startup file:\n  export {MACHINE_ID_VARIABLE}={}",
                state.machine_id
            ));
        }
        if let Err(error) = crate::runtime::require_nfs_home(state) {
            message.push_str(&format!(
                "\nThe runtime cannot start yet: {}",
                error.message()
            ));
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependencies::fake::{self, FakeDownloader};
    use crate::transaction::backup_path;
    use eden_core::lease::LeaseKind;
    use eden_test_support::TestContext;

    struct Host {
        context: TestContext,
        request: Request,
        dependencies: Dependencies,
        downloader: FakeDownloader,
    }

    impl Host {
        fn local() -> Self {
            let context = TestContext::new();
            let request = Request {
                home_mode: HomeMode::Local,
                machine_id: "host-a".to_owned(),
                account_home: context.home().to_path_buf(),
                local_home: context.home().to_path_buf(),
                data_dir: context.root().join("data/pixi-eden"),
                config_dir: context.root().join("config/pixi-eden"),
                pixi_home: None,
                command_bin: context.home().join(".local/bin"),
                installation: Installation::new(context.root().join("state/pixi-eden")),
            };
            let (dependencies, downloader) = fake::dependencies("pixi-binary", "direnv-binary");
            Self {
                context,
                request,
                dependencies,
                downloader,
            }
        }

        fn nfs() -> Self {
            let mut host = Self::local();
            host.request = host.nfs_request("host-a");
            host
        }

        fn nfs_request(&self, machine_id: &str) -> Request {
            let local_home = self.context.root().join("local").join(machine_id);
            fs::create_dir_all(&local_home).unwrap();
            Request {
                home_mode: HomeMode::Nfs,
                machine_id: machine_id.to_owned(),
                data_dir: local_home.join(".local/share/pixi-eden"),
                config_dir: local_home.join(".config/pixi-eden"),
                local_home,
                installation: nfs::installation(&nfs::shared_root(self.context.home()), machine_id),
                ..self.request.clone()
            }
        }

        fn run(&self, request: &Request, version: &str, action: Action) -> AppResult<String> {
            install_with(
                request,
                &Payload {
                    version,
                    binary: version.as_bytes(),
                },
                &self.dependencies,
                &self.downloader,
                action,
                LeaseRecovery::default(),
            )
        }

        fn install(&self, version: &str, action: Action) -> AppResult<String> {
            self.run(&self.request, version, action)
        }

        fn state(&self) -> State {
            self.request.installation.load().unwrap()
        }
    }

    #[test]
    fn a_fresh_install_records_and_provides_every_artifact() {
        let host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();

        let state = host.state();
        assert_eq!(state.generation, 1);
        assert_eq!(fs::read(&state.binary.path).unwrap(), b"0.10.0");
        assert_eq!(fs::read(&state.launcher.path).unwrap(), b"0.10.0");
        assert_eq!(fs::read(&state.pixi.path).unwrap(), b"pixi-binary");
        assert_eq!(fs::read(&state.direnv.path).unwrap(), b"direnv-binary");
        assert_eq!(state.release.shared_release_version, None);
        assert!(!host.request.installation.transaction_file().exists());
    }

    #[test]
    fn a_failed_download_leaves_nothing_behind() {
        for host in [Host::local(), Host::nfs()] {
            let host = Host {
                downloader: fake::offline(),
                ..host
            };
            host.install("0.10.0", Action::Fresh).unwrap_err();

            assert!(!host.request.data_dir.exists());
            assert!(!host.request.config_dir.exists());
            assert!(!host.request.installation.state_dir.exists());
            assert!(!nfs::shared_root(host.context.home()).exists());
        }
    }

    #[test]
    fn a_fresh_install_accepts_only_its_own_launcher() {
        let host = Host::local();
        let launcher = host.request.launcher();
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&launcher, b"unrelated").unwrap();
        host.install("0.10.0", Action::Fresh).unwrap_err();
        assert_eq!(fs::read(&launcher).unwrap(), b"unrelated");
        assert_eq!(host.downloader.fetched.get(), 0);

        fs::write(&launcher, b"0.10.0").unwrap();
        host.install("0.10.0", Action::Fresh).unwrap();
    }

    #[test]
    fn a_fresh_install_never_replaces_an_existing_file() {
        let host = Host::local();
        let pixi = host.request.data_dir.join("pixi/bin/pixi");
        fs::create_dir_all(pixi.parent().unwrap()).unwrap();
        fs::write(&pixi, b"mine").unwrap();

        host.install("0.10.0", Action::Fresh).unwrap_err();
        assert_eq!(fs::read(&pixi).unwrap(), b"mine");
    }

    #[test]
    fn merge_updates_a_verified_installation() {
        let mut host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();
        (host.dependencies, host.downloader) = fake::dependencies("pixi-v2", "direnv-binary");
        // `install.sh` replaces the launcher before the payload is updated.
        fs::write(host.request.launcher(), b"0.11.0").unwrap();

        host.install("0.11.0", Action::Merge).unwrap();

        let state = host.state();
        assert_eq!(state.generation, 2);
        assert_eq!(state.release.local_payload_version, "0.11.0");
        assert_eq!(fs::read(&state.binary.path).unwrap(), b"0.11.0");
        assert_eq!(fs::read(&state.pixi.path).unwrap(), b"pixi-v2");
        for artifact in state.artifacts() {
            assert!(!backup_path(&artifact.path).exists());
        }
    }

    #[test]
    fn merge_of_the_same_version_downloads_nothing_and_restores_the_launcher() {
        let host = Host {
            downloader: fake::offline(),
            ..{
                let host = Host::local();
                host.install("0.10.0", Action::Fresh).unwrap();
                host
            }
        };
        let message = host.install("0.10.0", Action::Merge).unwrap();
        assert!(message.contains("already up to date"));
        assert_eq!(host.state().generation, 1);

        fs::remove_file(host.request.launcher()).unwrap();
        host.install("0.10.0", Action::Merge).unwrap();
        assert_eq!(fs::read(host.request.launcher()).unwrap(), b"0.10.0");
    }

    #[test]
    fn merge_stops_at_changes_that_initialize_repairs() {
        let host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();
        let state = host.state();
        fs::write(&state.pixi.path, b"changed").unwrap();
        fs::remove_file(&state.direnv.path).unwrap();

        let error = host.install("0.10.0", Action::Merge).unwrap_err();
        assert!(error.message().contains("--reinstall-mode initialize"));
        assert_eq!(fs::read(&state.pixi.path).unwrap(), b"changed");

        host.install("0.10.0", Action::Initialize).unwrap();
        assert_eq!(host.state().generation, 2);
        assert_eq!(fs::read(&state.pixi.path).unwrap(), b"pixi-binary");
    }

    #[test]
    fn a_reinstall_is_refused_while_the_runtime_is_in_use() {
        for kind in [LeaseKind::Run, LeaseKind::HookParent] {
            let host = Host::local();
            host.install("0.10.0", Action::Fresh).unwrap();
            let lease_dir = host.request.installation.lease_dir();
            fs::create_dir(&lease_dir).unwrap();
            let registry = LeaseRegistry::new(&lease_dir, "host-a", 1).unwrap();
            let lease = registry.acquire(kind).unwrap();

            for action in [Action::Merge, Action::Initialize] {
                let fetched = host.downloader.fetched.get();
                let error = host.install("0.11.0", action).unwrap_err();
                assert!(error.message().contains("still in use"));
                assert_eq!(host.downloader.fetched.get(), fetched);
            }
            // The refusal must not block the runtime or a later attempt.
            assert_eq!(host.state().release.local_payload_version, "0.10.0");
            assert!(!host.request.installation.transaction_file().exists());
            registry.acquire(LeaseKind::Run).unwrap().release().unwrap();
            lease.release().unwrap();
            host.install("0.11.0", Action::Merge).unwrap();
        }
    }

    #[test]
    fn a_crashed_operation_is_recovered_by_the_next_install() {
        let host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();
        let lease_dir = host.request.installation.lease_dir();
        fs::create_dir(&lease_dir).unwrap();
        let registry = LeaseRegistry::new(&lease_dir, "host-a", 1).unwrap();
        std::mem::forget(registry.begin_deletion().unwrap());
        assert!(registry.acquire(LeaseKind::Run).is_err());

        host.install("0.11.0", Action::Merge).unwrap();
        let registry = LeaseRegistry::new(&lease_dir, "host-a", 2).unwrap();
        registry.acquire(LeaseKind::Run).unwrap().release().unwrap();
    }

    #[test]
    fn an_interrupted_uninstall_must_be_finished_first() {
        let host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();
        fs::write(host.request.installation.uninstall_file(), b"{}").unwrap();

        let error = host.install("0.10.0", Action::Initialize).unwrap_err();
        assert!(error.message().contains("uninstall` again"));
    }

    #[test]
    fn an_install_interrupted_after_its_commit_is_finished_and_reported() {
        let host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();
        let finish = |version: &str| {
            let payload = Payload {
                version,
                binary: version.as_bytes(),
            };
            fs::write(
                host.request.installation.transaction_file(),
                r#"{"version":1,"phase":"cleanup","managed_roots":[],"entries":[]}"#,
            )
            .unwrap();
            assert!(recover_interruption(&host.request, &payload).unwrap());
            report_completed(&host.request, &payload).unwrap()
        };

        assert!(finish("0.10.0").unwrap().contains("Installed PixiEden"));
        // Another version still has to be installed over the finished one.
        assert_eq!(finish("0.11.0"), None);
    }

    #[test]
    fn a_changed_machine_id_is_explained() {
        for host in [Host::local(), Host::nfs()] {
            host.install("0.10.0", Action::Fresh).unwrap();
            let is_nfs = host.request.home_mode == HomeMode::Nfs;
            let mut request = host.request.clone();
            request.machine_id = "host-b".to_owned();
            if is_nfs {
                request.installation =
                    nfs::installation(&nfs::shared_root(host.context.home()), "host-b");
            }

            let action = if is_nfs { Action::Fresh } else { Action::Merge };
            let error = host.run(&request, "0.10.0", action).unwrap_err();

            assert!(error.message().contains("--machine-id host-a"), "{error}");
            host.state();
        }
    }

    #[test]
    fn a_reinstall_cannot_move_the_installation() {
        let host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();
        let elsewhere = host.context.root().join("elsewhere");
        for moved in [
            Request {
                data_dir: elsewhere.clone(),
                ..host.request.clone()
            },
            Request {
                pixi_home: Some(elsewhere.clone()),
                ..host.request.clone()
            },
            Request {
                command_bin: elsewhere.clone(),
                ..host.request.clone()
            },
            Request {
                machine_id: "host-b".to_owned(),
                ..host.request.clone()
            },
        ] {
            assert!(host.run(&moved, "0.10.0", Action::Initialize).is_err());
        }
        assert!(!elsewhere.exists());
    }

    #[test]
    fn an_explicit_pixi_home_is_remembered() {
        let mut host = Host::local();
        let pixi_home = host.context.root().join("custom-pixi");
        host.request.pixi_home = Some(pixi_home.clone());
        host.install("0.10.0", Action::Fresh).unwrap();
        host.request.pixi_home = None;

        host.install("0.11.0", Action::Merge).unwrap();
        assert_eq!(host.state().pixi_home, pixi_home);
    }

    #[test]
    fn hosts_share_releases_but_not_payloads() {
        let host = Host::nfs();
        host.install("0.10.0", Action::Fresh).unwrap();
        let second = host.nfs_request("host-b");
        host.run(&second, "0.10.0", Action::Fresh).unwrap();

        let state = second.installation.load().unwrap();
        assert!(state.data_dir.starts_with(&second.local_home));
        assert!(
            state
                .config_dir
                .starts_with(second.local_home.join(".config"))
        );
        assert_ne!(state.binary.path, host.state().binary.path);
        assert_eq!(state.launcher.path, host.state().launcher.path);
        assert_eq!(
            state.release.shared_release_version.as_deref(),
            Some("0.10.0")
        );
    }

    #[test]
    fn an_older_program_never_downgrades_the_shared_release() {
        let host = Host::nfs();
        host.install("0.11.0", Action::Fresh).unwrap();
        let second = host.nfs_request("host-b");

        assert!(host.run(&second, "0.10.0", Action::Fresh).is_err());
        assert!(!second.installation.exists().unwrap());
        host.run(&second, "0.11.0", Action::Fresh).unwrap();
    }

    #[test]
    fn a_new_host_joins_after_updates_replaced_the_launcher() {
        let host = Host::nfs();
        host.install("0.10.0", Action::Fresh).unwrap();
        host.install("0.11.0", Action::Merge).unwrap();
        // A pinned `install.sh` may leave the launcher of any published release.
        fs::write(host.request.launcher(), b"0.10.0").unwrap();

        host.run(&host.nfs_request("host-b"), "0.11.0", Action::Fresh)
            .unwrap();
        assert_eq!(fs::read(host.request.launcher()).unwrap(), b"0.11.0");
    }

    #[test]
    fn reinstall_choices_are_explicit() {
        let host = Host::local();
        let installation = &host.request.installation;
        let base = InstallArgs {
            home_mode: None,
            local_home: None,
            machine_id: None,
            pixi_home: None,
            yes: true,
            reinstall_mode: None,
            force_stale_lease: Vec::new(),
            confirm_initialize: false,
        };
        assert_eq!(select_action(&base, installation).unwrap(), Action::Fresh);
        host.install("0.10.0", Action::Fresh).unwrap();

        assert!(select_action(&base, installation).is_err());
        let merge = InstallArgs {
            reinstall_mode: Some(ReinstallMode::Merge),
            ..base
        };
        assert_eq!(select_action(&merge, installation).unwrap(), Action::Merge);
        let initialize = InstallArgs {
            reinstall_mode: Some(ReinstallMode::Initialize),
            ..merge
        };
        let error = select_action(&initialize, installation).unwrap_err();
        assert!(error.message().contains("--confirm-initialize"));
        let confirmed = InstallArgs {
            confirm_initialize: true,
            ..initialize
        };
        assert_eq!(
            select_action(&confirmed, installation).unwrap(),
            Action::Initialize
        );

        assert_eq!(parse_reinstall_mode("m").unwrap(), ReinstallMode::Merge);
        assert!(parse_reinstall_mode("").is_err());
        assert!(parse_reinstall_mode("yes").is_err());
    }

    #[test]
    fn directories_that_cannot_work_are_refused_before_the_download() {
        let host = Host::local();
        host.request.require_usable_directories().unwrap();
        let root = host.context.root();
        let file = host.context.write_fixture("file", "");
        let link = root.join("link");
        std::os::unix::fs::symlink(host.context.home(), &link).unwrap();
        for path in [root.join("a:b"), file.join("pixi"), link.join("pixi")] {
            let mut request = host.request.clone();
            request.pixi_home = Some(path.clone());
            let error = request.require_usable_directories().unwrap_err();
            assert!(error.message().contains("--pixi-home"), "{error}");

            let mut request = host.request.clone();
            request.command_bin = path;
            let error = request.require_usable_directories().unwrap_err();
            assert!(error.message().contains("XDG_BIN_HOME"), "{error}");
        }
    }

    #[test]
    fn a_global_package_cannot_replace_the_managed_direnv() {
        let host = Host::local();
        host.install("0.10.0", Action::Fresh).unwrap();
        fs::write(host.state().pixi_home.join("bin/direnv"), b"global").unwrap();
        host.state();
    }

    /// Lets another holder take the lock over while the download runs.
    struct LockTakeover<'a> {
        downloader: &'a FakeDownloader,
        lock_file: PathBuf,
    }

    impl Downloader for LockTakeover<'_> {
        fn fetch(&self, url: &str) -> AppResult<Vec<u8>> {
            eden_test_support::replace_file(&self.lock_file);
            self.downloader.fetch(url)
        }
    }

    #[test]
    fn a_lock_lost_during_the_download_stops_before_anything_is_written() {
        for host in [Host::local(), Host::nfs()] {
            let downloader = LockTakeover {
                downloader: &host.downloader,
                lock_file: host.request.installation.lock_file(),
            };

            let error = install_with(
                &host.request,
                &Payload {
                    version: "0.10.0",
                    binary: b"0.10.0",
                },
                &host.dependencies,
                &downloader,
                Action::Fresh,
                LeaseRecovery::default(),
            )
            .unwrap_err();

            assert!(error.message().contains("lock"), "{error}");
            assert!(!host.request.launcher().exists());
            assert!(!host.request.data_dir.join("bin/pixi-eden").exists());
            assert!(!host.request.installation.state_file().exists());
            let shared_root = nfs::shared_root(host.context.home());
            assert!(!shared_root.join("current.json").exists());
        }
    }
}
