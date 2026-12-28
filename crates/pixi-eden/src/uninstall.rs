use crate::operation::{Operation, exclusively, recover_requested_leases};
use crate::paths::{self, Installation};
use crate::transaction::{self, remove_temporary_files, to_json};
use crate::{PROGRAM, UninstallArgs, nfs, pixi_global};
use eden_core::atomic::{AtomicWrite, atomic_write, remove_verified_regular};
use eden_core::lease::LeaseRegistry;
use eden_core::prompt::confirm;
use eden_core::safe_fs::{
    FilesystemKind, filesystem_kind, path_is_occupied, read_owned_file, try_path_is_occupied,
};
use eden_core::state::{HomeMode, State, sha256_file, sha256_is_well_formed};
use eden_core::{AppError, AppResult, ErrorKind, finish_with};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const MANIFEST_VERSION: u32 = 1;

/// Everything needed to finish an uninstall after the state itself was removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    manifest_version: u32,
    state: State,
    state_sha256: String,
    /// The launcher found at the start, which `install.sh` may have updated after the install.
    launcher_sha256: Option<String>,
}

pub fn uninstall(args: &UninstallArgs) -> AppResult<String> {
    paths::refuse_active_runtime("uninstall")?;
    let installation = paths::discover()?;
    let has_abandoned_release = || {
        installation
            .shared_root()
            .map_or(Ok(false), nfs::is_abandoned)
    };
    if !installation.exists()? && !has_abandoned_release()? {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "PixiEden is not installed: {} does not exist",
                installation.state_file().display()
            ),
        ));
    }
    let running_sha256 = sha256_file(Path::new("/proc/self/exe")).ok();
    uninstall_from(&installation, args, running_sha256.as_deref())
}

fn uninstall_from(
    installation: &Installation,
    args: &UninstallArgs,
    running_sha256: Option<&str>,
) -> AppResult<String> {
    let remove = || {
        let message = exclusively(installation, |operation| {
            uninstall_locked(installation, args, running_sha256, operation)
        })?;
        // The installer lock inside the directory is released by now.
        let _ = fs::remove_dir(&installation.state_dir);
        Ok(message)
    };
    match installation.shared_root() {
        Some(shared_root) => {
            let message = remove()?;
            // Another host may have joined since, so the last host is determined again.
            nfs::exclusively(shared_root, |_| {
                if !nfs::is_in_use(shared_root)? {
                    nfs::remove_empty_directories(shared_root);
                }
                Ok(message)
            })
        }
        None => remove(),
    }
}

fn uninstall_locked(
    installation: &Installation,
    args: &UninstallArgs,
    running_sha256: Option<&str>,
    operation: &Operation<'_>,
) -> AppResult<String> {
    transaction::recover(installation, running_sha256)?;
    if !installation.exists()? {
        if let Some(shared_root) = installation.shared_root() {
            nfs::remove_abandoned_releases(shared_root)?;
        }
        remove_temporary_files(&installation.state_dir);
        return Ok("Removed an install that had not completed".to_owned());
    }
    let resumed = try_path_is_occupied(&installation.uninstall_file())?;
    let manifest = if resumed {
        Manifest::load(installation)?.accept_running_launcher(running_sha256)?
    } else {
        Manifest::from_state(installation, running_sha256)?
    };
    let state = &manifest.state;
    let shared_root = installation.shared_root();
    // Evaluated on every run, because hosts may have joined or left since an interruption.
    let is_last_host = match shared_root {
        Some(shared_root) => {
            nfs::peers(shared_root, &state.account_home, &state.machine_id)?.is_empty()
        }
        None => true,
    };
    let files = manifest.files(installation, is_last_host || has_private_launcher(state)?);
    for (path, sha256) in &files {
        require_unchanged(state, path, sha256, resumed)?;
    }
    if !resumed && !try_path_is_occupied(&state.pixi.path)? {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "{} is missing, so exposed commands cannot be checked; restore it with `{}` first",
                state.pixi.path.display(),
                nfs::repair_command(state)
            ),
        ));
    }
    if !args.yes {
        confirm(
            PROGRAM,
            &format!(
                "Remove PixiEden {} from {}?",
                state.release.local_payload_version,
                state.data_dir.display()
            ),
            "--yes",
        )?;
    }

    let lease_dir = eden_core::safe_fs::ensure_owned_directory(&installation.lease_dir())?;
    let registry = LeaseRegistry::new(lease_dir, &state.machine_id, state.generation)?;
    registry.clear_abandoned_deletion()?;
    recover_requested_leases(&registry, &args.force_stale_lease, args.yes)?;
    let deletion = registry.begin_deletion()?;
    let removed = (|| {
        // The confirmation above may have taken long.
        operation.verify()?;
        if !resumed {
            pixi_global::require_no_exposures(state)?;
            atomic_write(AtomicWrite::new(
                &installation.uninstall_file(),
                &to_json(&manifest)?,
                0o600,
            ))?;
        }
        if let Some(shared_root) = shared_root.filter(|_| is_last_host) {
            nfs::remove_releases(shared_root)?;
        }
        for (path, sha256) in &files {
            if try_path_is_occupied(path)? {
                remove_verified_regular(path, sha256)?;
            }
        }
        Ok(())
    })();
    finish_with(removed, deletion.finish(), "clearing the deletion marker")?;
    // Until this point every step can be repeated from the manifest.
    let manifest_file = installation.uninstall_file();
    remove_verified_regular(&manifest_file, &sha256_file(&manifest_file)?)?;
    let kept = remove_empty_directories(installation, state);
    let mut message = format!(
        "Uninstalled PixiEden {}",
        state.release.local_payload_version
    );
    if !kept.is_empty() {
        message.push_str("\nKept directories that still contain packages or caches:");
        for path in kept {
            message.push_str(&format!("\n  {}", path.display()));
        }
    }
    Ok(message)
}

impl Manifest {
    fn from_state(installation: &Installation, running_sha256: Option<&str>) -> AppResult<Self> {
        let state = installation.load_declared()?;
        let manifest = Self {
            manifest_version: MANIFEST_VERSION,
            state_sha256: sha256_file(&installation.state_file())?,
            // A mismatch is reported against the recorded hash when the launcher must go.
            launcher_sha256: try_path_is_occupied(&state.launcher.path)?
                .then(|| state.launcher.sha256.clone()),
            state,
        }
        .accept_running_launcher(running_sha256)?;
        manifest.validate(installation)?;
        Ok(manifest)
    }

    /// Accept a launcher that `install.sh` replaced, before or during an interrupted uninstall,
    /// by the program that is running now.
    fn accept_running_launcher(mut self, running_sha256: Option<&str>) -> AppResult<Self> {
        let launcher = &self.state.launcher.path;
        if let Some(running) = running_sha256 {
            if try_path_is_occupied(launcher)? && sha256_file(launcher)? == running {
                self.launcher_sha256 = Some(running.to_owned());
            }
        }
        Ok(self)
    }

    fn load(installation: &Installation) -> AppResult<Self> {
        let path = installation.uninstall_file();
        let manifest: Self = serde_json::from_slice(&read_owned_file(&path)?).map_err(|error| {
            AppError::new(
                ErrorKind::User,
                format!("invalid uninstall manifest {}: {error}", path.display()),
            )
        })?;
        manifest.validate(installation)?;
        Ok(manifest)
    }

    /// Validate that every path to remove belongs to the installation at this location.
    fn validate(&self, installation: &Installation) -> AppResult {
        self.state.validate_declaration(&installation.state_dir)?;
        let is_nfs = self.state.home_mode == HomeMode::Nfs;
        let expected = is_nfs.then(|| {
            nfs::installation(
                &nfs::shared_root(&self.state.account_home),
                &self.state.machine_id,
            )
        });
        if self.manifest_version != MANIFEST_VERSION
            || !sha256_is_well_formed(&self.state_sha256)
            || !self
                .launcher_sha256
                .as_deref()
                .is_none_or(sha256_is_well_formed)
            || installation.shared_root().is_some() != is_nfs
            || expected.is_some_and(|expected| expected != *installation)
        {
            return Err(AppError::new(
                ErrorKind::User,
                "the uninstall manifest does not describe this installation",
            ));
        }
        Ok(())
    }

    /// The files to remove, with the state last because it identifies the installation.
    fn files(&self, installation: &Installation, with_launcher: bool) -> Vec<(PathBuf, String)> {
        let state = &self.state;
        let mut files: Vec<_> = [
            &state.binary,
            &state.runtime_artifact,
            &state.pixi,
            &state.direnv,
        ]
        .into_iter()
        .map(|artifact| (artifact.path.clone(), artifact.sha256.clone()))
        .collect();
        if let Some(sha256) = self.launcher_sha256.as_ref().filter(|_| with_launcher) {
            files.push((state.launcher.path.clone(), sha256.clone()));
        }
        files.push((installation.state_file(), self.state_sha256.clone()));
        files
    }
}

/// Whether no other host can start PixiEden through this launcher.
///
/// All hosts share the one in the account home, but `XDG_BIN_HOME` may select a local directory.
fn has_private_launcher(state: &State) -> AppResult<bool> {
    let launcher = &state.launcher.path;
    Ok(!launcher.starts_with(&state.account_home)
        && try_path_is_occupied(launcher)?
        && filesystem_kind(launcher)? == FilesystemKind::Local)
}

fn require_unchanged(state: &State, path: &Path, sha256: &str, resumed: bool) -> AppResult {
    if !try_path_is_occupied(path)? || sha256_file(path)? == sha256 {
        return Ok(());
    }
    // An interrupted uninstall can only be finished, not repaired.
    let hint = if resumed {
        "move it away and run `pixi-eden uninstall` again".to_owned()
    } else {
        format!(
            "restore it with `{}`, or move it away",
            nfs::repair_command(state)
        )
    };
    Err(AppError::new(
        ErrorKind::User,
        format!("a managed file was changed: {}; {hint}", path.display()),
    ))
}

/// Remove the directories that became empty and return the managed ones that did not.
fn remove_empty_directories(installation: &Installation, state: &State) -> Vec<PathBuf> {
    let managed = [&state.pixi_home, &state.data_dir, &state.config_dir];
    let nested = [
        installation.lease_dir(),
        state.pixi_home.join("bin"),
        state.data_dir.join("bin"),
        state.data_dir.join("cache"),
        state.data_dir.join("tmp"),
    ];
    for directory in nested
        .iter()
        .chain(managed)
        .chain([&installation.state_dir])
    {
        remove_temporary_files(directory);
        let _ = fs::remove_dir(directory);
    }
    let mut kept: Vec<PathBuf> = Vec::new();
    for directory in managed.into_iter().rev() {
        if path_is_occupied(directory) && !kept.iter().any(|kept| directory.starts_with(kept)) {
            kept.push(directory.clone());
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Fixture;
    use eden_core::lease::LeaseKind;
    use eden_core::state::sha256_bytes;

    const YES: UninstallArgs = UninstallArgs {
        yes: true,
        force_stale_lease: Vec::new(),
    };

    fn uninstall(fixture: &Fixture) -> AppResult<String> {
        uninstall_from(&fixture.installation(), &YES, None)
    }

    fn assert_removed(fixture: &Fixture) {
        for artifact in fixture.state.artifacts() {
            assert!(!artifact.path.exists(), "{}", artifact.path.display());
        }
        assert!(!fixture.state.state_dir.exists());
        assert!(!fixture.state.data_dir.exists());
        assert!(!fixture.state.config_dir.exists());
    }

    /// Write the manifest as an uninstall does before it removes the first file.
    fn begin(fixture: &Fixture) {
        let installation = fixture.installation();
        let manifest = Manifest::from_state(&installation, None).unwrap();
        fs::write(installation.uninstall_file(), to_json(&manifest).unwrap()).unwrap();
    }

    #[test]
    fn removes_everything_it_installed_and_keeps_the_rest() {
        let fixture = Fixture::new();
        let command_bin = fixture.state.launcher.path.parent().unwrap();
        fs::write(command_bin.join("eden-home"), b"other program").unwrap();

        uninstall(&fixture).unwrap();

        assert_removed(&fixture);
        assert!(command_bin.join("eden-home").exists());
    }

    #[test]
    fn reports_directories_that_hold_packages() {
        let fixture = Fixture::new();
        let package = fixture.state.pixi_home.join("envs/tool");
        fs::create_dir_all(&package).unwrap();

        let message = uninstall(&fixture).unwrap();

        assert!(message.contains(&fixture.state.data_dir.display().to_string()));
        assert!(package.exists());
    }

    #[test]
    fn an_interruption_after_any_step_can_be_resumed() {
        for nfs in [false, true] {
            let new = || if nfs { Fixture::nfs() } else { Fixture::new() };
            let steps = {
                let fixture = new();
                let installation = fixture.installation();
                Manifest::from_state(&installation, None)
                    .unwrap()
                    .files(&installation, true)
                    .len()
            };
            for removed in 0..=steps {
                let fixture = new();
                let installation = fixture.installation();
                begin(&fixture);
                let files = Manifest::load(&installation)
                    .unwrap()
                    .files(&installation, true);
                for (path, _) in &files[..removed] {
                    fs::remove_file(path).unwrap();
                }
                fs::create_dir_all(installation.lease_dir()).unwrap();
                let registry =
                    LeaseRegistry::new(installation.lease_dir(), "test-machine", 1).unwrap();
                std::mem::forget(registry.begin_deletion().unwrap());

                uninstall(&fixture).unwrap();
                assert_removed(&fixture);
            }
        }
    }

    #[test]
    fn a_changed_file_stops_before_anything_is_removed() {
        for resumed in [false, true] {
            let fixture = Fixture::new();
            if resumed {
                begin(&fixture);
            }
            fs::write(&fixture.state.direnv.path, b"changed").unwrap();

            let error = uninstall(&fixture).unwrap_err();

            assert!(error.message().contains("was changed"));
            for artifact in fixture.state.artifacts() {
                assert!(artifact.path.exists());
            }
            assert_eq!(fixture.installation().uninstall_file().exists(), resumed);
        }
    }

    #[test]
    fn a_missing_file_is_accepted_except_the_tool_that_reports_exposures() {
        let fixture = Fixture::new();
        fs::remove_file(&fixture.state.direnv.path).unwrap();
        uninstall(&fixture).unwrap();
        assert_removed(&fixture);

        let fixture = Fixture::new();
        fs::remove_file(&fixture.state.pixi.path).unwrap();
        assert!(uninstall(&fixture).is_err());
        assert!(fixture.state.binary.path.exists());
    }

    #[test]
    fn a_launcher_is_removed_only_when_it_is_recorded_or_running() {
        let fixture = Fixture::new();
        fs::write(&fixture.state.launcher.path, b"updated").unwrap();
        assert!(uninstall(&fixture).is_err());

        let running = sha256_bytes(b"updated");
        uninstall_from(&fixture.installation(), &YES, Some(&running)).unwrap();
        assert_removed(&fixture);
    }

    #[test]
    fn every_kind_of_live_lease_and_every_exposure_blocks_removal() {
        for kind in [LeaseKind::Run, LeaseKind::Shell, LeaseKind::HookParent] {
            let fixture = Fixture::new();
            let lease_dir = fixture.installation().lease_dir();
            fs::create_dir(&lease_dir).unwrap();
            let registry = LeaseRegistry::new(&lease_dir, "test-machine", 1).unwrap();
            let lease = registry.acquire(kind).unwrap();
            assert!(
                uninstall(&fixture)
                    .unwrap_err()
                    .message()
                    .contains("still in use")
            );
            lease.release().unwrap();

            fixture.set_global(r#"[{"name":"env","exposed":[{"exposed_name":"jj"}]}]"#);
            assert!(uninstall(&fixture).is_err());
            // Neither refusal may leave the runtime blocked.
            registry.acquire(kind).unwrap().release().unwrap();
            assert!(!fixture.installation().uninstall_file().exists());

            fixture.set_global("[]");
            fs::remove_dir(fixture.state.pixi_home.join("envs")).unwrap();
            uninstall(&fixture).unwrap();
            assert_removed(&fixture);
        }
    }

    #[test]
    fn an_interrupted_uninstall_accepts_the_launcher_that_the_installer_put_back() {
        let fixture = Fixture::new();
        begin(&fixture);
        fs::write(&fixture.state.launcher.path, b"installer").unwrap();
        let error = uninstall(&fixture).unwrap_err();
        assert!(error.message().contains("run `pixi-eden uninstall` again"));

        let running = sha256_bytes(b"installer");
        uninstall_from(&fixture.installation(), &YES, Some(&running)).unwrap();

        assert_removed(&fixture);
    }

    #[test]
    fn a_manifest_that_describes_another_installation_is_refused() {
        let fixture = Fixture::nfs();
        let installation = fixture.installation();
        let original = Manifest::from_state(&installation, None).unwrap();
        let other = fixture.context.root().join("other");
        fs::create_dir(&other).unwrap();
        let tamper = |change: &dyn Fn(&mut Manifest)| {
            let mut manifest = original.clone();
            change(&mut manifest);
            fs::write(installation.uninstall_file(), to_json(&manifest).unwrap()).unwrap();
            assert!(uninstall(&fixture).is_err());
            for artifact in fixture.state.artifacts() {
                assert!(artifact.path.exists());
            }
        };
        tamper(&|manifest| manifest.state.state_dir = other.clone());
        tamper(&|manifest| manifest.state.account_home = other.clone());
        tamper(&|manifest| manifest.state.machine_id = "other".to_owned());
        tamper(&|manifest| manifest.state.home_mode = HomeMode::Local);
        tamper(&|manifest| manifest.state.binary.path = fixture.context.home().join(".bashrc"));
        tamper(&|manifest| manifest.state_sha256 = "short".to_owned());
        tamper(&|manifest| manifest.manifest_version = 2);
    }

    #[test]
    fn only_the_last_host_removes_the_launcher_and_releases() {
        let fixture = Fixture::nfs();
        let shared_root = nfs::shared_root(fixture.context.home());
        nfs::publish(&shared_root, "0.10.0", b"binary").unwrap();
        let peer = nfs::installation(&shared_root, "peer");
        let mut peer_state = fixture.state.clone();
        peer_state.machine_id = "peer".to_owned();
        peer_state.state_dir = peer.state_dir.clone();
        peer_state.managed_roots.push(peer.state_dir.clone());
        fs::create_dir_all(&peer.state_dir).unwrap();
        fs::write(peer.state_file(), to_json(&peer_state).unwrap()).unwrap();

        uninstall(&fixture).unwrap();
        assert!(!fixture.state.binary.path.exists());
        assert!(fixture.state.launcher.path.exists());
        nfs::read_current(&shared_root).unwrap();

        // The peer has no local files left, as after an interruption of its own uninstall.
        let manifest = Manifest {
            manifest_version: MANIFEST_VERSION,
            launcher_sha256: Some(peer_state.launcher.sha256.clone()),
            state_sha256: sha256_file(&peer.state_file()).unwrap(),
            state: peer_state,
        };
        fs::write(peer.uninstall_file(), to_json(&manifest).unwrap()).unwrap();
        uninstall_from(&peer, &YES, None).unwrap();
        assert!(!fixture.state.launcher.path.exists());
        assert!(!shared_root.exists());
    }

    #[test]
    fn each_host_removes_a_launcher_that_no_other_host_can_use() {
        let mut fixture = Fixture::nfs();
        let shared_launcher = fixture.state.launcher.path.clone();
        assert!(!has_private_launcher(&fixture.state).unwrap());

        let private_bin = fixture.context.root().join("host-bin");
        fs::create_dir(&private_bin).unwrap();
        fixture.state.launcher.path = private_bin.join("pixi-eden");
        fs::rename(&shared_launcher, &fixture.state.launcher.path).unwrap();

        assert!(has_private_launcher(&fixture.state).unwrap());
    }

    #[test]
    fn an_install_that_never_completed_is_removed() {
        let fixture = Fixture::new();
        let installation = fixture.installation();
        fs::remove_file(installation.state_file()).unwrap();
        let journal = serde_json::json!({
            "version": 1,
            "phase": "commit",
            "managed_roots": fixture.state.managed_roots,
            "entries": [{
                "path": fixture.state.binary.path,
                "original_sha256": null,
                "replacement_sha256": fixture.state.binary.sha256,
            }],
        });
        fs::write(installation.transaction_file(), journal.to_string()).unwrap();

        uninstall(&fixture).unwrap();
        assert!(!fixture.state.binary.path.exists());
        assert!(!installation.state_dir.exists());
    }

    #[test]
    fn a_machine_that_cannot_be_inspected_keeps_the_shared_releases() {
        use std::os::unix::fs::PermissionsExt;

        if eden_core::safe_fs::current_uid() == 0 {
            return;
        }
        let fixture = Fixture::nfs();
        let shared_root = nfs::shared_root(fixture.context.home());
        nfs::publish(&shared_root, "0.10.0", b"binary").unwrap();
        let machines = shared_root.join(nfs::MACHINES);
        // Without the search permission the machines are listed, but cannot be inspected.
        let set_mode = |mode| {
            fs::set_permissions(&machines, fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o600);
        let peers = nfs::peers(&shared_root, fixture.context.home(), "test-machine");
        let in_use = nfs::is_abandoned(&shared_root);
        let removed = nfs::remove_abandoned_releases(&shared_root);
        set_mode(0o700);

        assert!(peers.is_err() && in_use.is_err() && removed.is_err());
        nfs::read_current(&shared_root).unwrap();
    }

    #[test]
    fn a_lost_lock_stops_before_anything_is_removed() {
        let fixture = Fixture::new();
        let installation = fixture.installation();

        let error = exclusively(&installation, |operation| {
            eden_test_support::replace_file(&installation.lock_file());
            uninstall_locked(&installation, &YES, None, operation)
        })
        .unwrap_err();

        assert!(error.message().contains("lock"), "{error}");
        for artifact in fixture.state.artifacts() {
            assert!(artifact.path.exists(), "{}", artifact.path.display());
        }
        assert!(installation.state_file().exists());
        assert!(!installation.uninstall_file().exists());
    }
}
