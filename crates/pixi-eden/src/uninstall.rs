use crate::UninstallArgs;
use eden_core::atomic::{AtomicWrite, atomic_write, quarantine, remove_verified_regular};
use eden_core::lease::{LeaseRegistry, LeaseStatus};
use eden_core::safe_fs::{
    ensure_owned_directory, validate_absolute_path, validate_canonical_path,
    validate_owned_directory, validate_owned_regular_file,
};
use eden_core::state::{State, sha256_file};
use eden_core::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

const MANIFEST_VERSION: u32 = 1;
const MANIFEST_NAME: &str = "uninstall-v1.json";
const FINALIZED_NAME: &str = "uninstall-finalized-v1.json";
const DONE_PREFIX: &str = ".uninstall-done-";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UninstallEntry {
    original: PathBuf,
    quarantine: PathBuf,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UninstallManifest {
    manifest_version: u32,
    machine_id: String,
    generation: u64,
    state_file: PathBuf,
    state_dir: PathBuf,
    managed_roots: Vec<PathBuf>,
    entries: Vec<UninstallEntry>,
    #[serde(default)]
    shared_release_root: Option<PathBuf>,
    #[serde(default)]
    last_nfs_host: bool,
}

struct UninstallResult {
    message: String,
    shared_cleanup_root: Option<PathBuf>,
}

pub fn uninstall(args: &UninstallArgs) -> AppResult<String> {
    let (state_file, state_dir, exists) = crate::runtime::state_location_from_environment()?;
    if !exists {
        return Err(AppError::new(
            ErrorKind::User,
            format!("state file is unavailable: {}", state_file.display()),
        ));
    }
    ensure_owned_directory(&state_dir).map_err(AppError::from)?;
    let state = eden_core::state::load(&state_file, &state_dir).map_err(AppError::from)?;
    let lock = crate::install::acquire_installer_lock(&state_dir.join(".install.lock"))?;
    let shared_lock = if state.home_mode == eden_core::state::HomeMode::Nfs {
        let root = state.account_home.join(".local/state/pixi-eden-nfs");
        match crate::nfs::acquire_operation_lock(&root) {
            Ok(shared) => Some(shared),
            Err(error) => {
                lock.release().map_err(AppError::from)?;
                return Err(error);
            }
        }
    } else {
        None
    };
    let uninstall_result = uninstall_locked(args, &state_dir, &state);
    let local_release = lock.release();
    let result = match (uninstall_result, local_release) {
        (Ok(result), Ok(())) => {
            let _ = fs::remove_dir(&state_dir);
            if let Some(shared_root) = result.shared_cleanup_root {
                crate::nfs::remove_last_shared(&shared_root).map(|()| result.message)
            } else {
                Ok(result.message)
            }
        }
        (Err(original), Ok(())) => Err(original),
        (Ok(_), Err(local)) => Err(AppError::new(
            ErrorKind::System,
            format!("uninstall completed but installer lock release failed: {local}"),
        )),
        (Err(original), Err(local)) => Err(AppError::new(
            original.kind(),
            format!("{original}; installer lock release also failed: {local}"),
        )),
    };
    let shared_release = shared_lock.map(|lock| lock.release()).transpose();
    match (result, shared_release) {
        (Ok(message), Ok(None | Some(()))) => Ok(message),
        (Err(original), Ok(None | Some(()))) => Err(original),
        (Ok(_), Err(shared)) => Err(AppError::new(
            ErrorKind::System,
            format!("uninstall completed but NFS operation lock release failed: {shared}"),
        )),
        (Err(original), Err(shared)) => Err(AppError::new(
            original.kind(),
            format!("{original}; NFS operation lock release also failed: {shared}"),
        )),
    }
}

fn uninstall_locked(
    args: &UninstallArgs,
    state_dir: &Path,
    state: &State,
) -> AppResult<UninstallResult> {
    if env::var_os("PIXI_EDEN_ACTIVE_RUNTIME").is_some() {
        return Err(AppError::new(
            ErrorKind::User,
            "cannot uninstall from an active PixiEden runtime",
        ));
    }
    let manifest_path = state_dir.join(MANIFEST_NAME);
    let finalized_path = state_dir.join(FINALIZED_NAME);
    let finalized = finalized_path.exists();
    let manifest = if finalized {
        load_manifest(&finalized_path)?
    } else if manifest_path.exists() {
        load_manifest(&manifest_path)?
    } else {
        manifest_from_state(state)?
    };
    validate_manifest(&manifest, state)?;
    if !args.yes {
        confirm_uninstall(&manifest, io::stdin().lock(), io::stderr())?;
    }

    let lease_dir =
        ensure_owned_directory(&manifest.state_dir.join("leases")).map_err(AppError::from)?;
    let registry = LeaseRegistry::new(lease_dir, &manifest.machine_id, manifest.generation)
        .map_err(AppError::from)?;
    recover_requested_lease(args.force_stale_lease.as_deref(), args.yes, &registry)?;
    let deletion = registry.begin_deletion().map_err(AppError::from)?;
    if state_dir.join("state.json").exists() {
        if let Err(original) = crate::install::ensure_no_global_exposures(state) {
            if let Err(cleanup) = deletion.finish() {
                return Err(AppError::new(
                    ErrorKind::System,
                    format!("{original}; could not clear deleting marker: {cleanup}"),
                ));
            }
            return Err(original);
        }
    }

    if !finalized && !manifest_path.exists() {
        let serialized = serde_json::to_vec_pretty(&manifest).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not encode uninstall manifest: {error}"),
            )
        })?;
        atomic_write(AtomicWrite::new(&manifest_path, &serialized, 0o600))
            .map_err(AppError::from)?;
    }

    if !finalized {
        purge_manifest(&manifest, state_dir)?;
        let serialized = serde_json::to_vec_pretty(&manifest).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not encode finalized uninstall manifest: {error}"),
            )
        })?;
        atomic_write(AtomicWrite::new(&finalized_path, &serialized, 0o600))
            .map_err(AppError::from)?;
    }
    deletion.finish().map_err(AppError::from)?;
    remove_completion_markers(&manifest, state_dir)?;
    if manifest_path.exists() {
        let manifest_hash = sha256_file(&manifest_path).map_err(AppError::from)?;
        remove_verified_regular(&manifest_path, &manifest_hash).map_err(AppError::from)?;
    }
    let finalized_hash = sha256_file(&finalized_path).map_err(AppError::from)?;
    remove_verified_regular(&finalized_path, &finalized_hash).map_err(AppError::from)?;
    remove_empty_managed_directories(&manifest);
    Ok(UninstallResult {
        message: format!(
            "Uninstalled verified PixiEden resources for generation {}",
            manifest.generation
        ),
        shared_cleanup_root: manifest
            .last_nfs_host
            .then_some(manifest.shared_release_root)
            .flatten(),
    })
}

fn manifest_from_state(state: &State) -> AppResult<UninstallManifest> {
    let generation = state.generation;
    let entry = |path: &Path, hash: &str| UninstallEntry {
        original: path.to_path_buf(),
        quarantine: quarantine_path(path, generation),
        sha256: hash.to_owned(),
    };
    let shared_release_root = if state.home_mode == eden_core::state::HomeMode::Nfs {
        Some(state.account_home.join(".local/state/pixi-eden-nfs"))
    } else {
        None
    };
    let peer_count = shared_release_root
        .as_deref()
        .map(|root| valid_peer_count(root, &state.machine_id, &state.account_home))
        .transpose()?
        .unwrap_or(0);
    let last_nfs_host = shared_release_root.is_some() && peer_count == 0;
    let mut entries = vec![
        entry(&state.binary.path, &state.binary.sha256),
        entry(&state.runtime_artifact.path, &state.runtime_artifact.sha256),
        entry(&state.pixi.path, &state.pixi.sha256),
        entry(&state.direnv.path, &state.direnv.sha256),
        entry(
            &state.state_dir.join("state.json"),
            &sha256_file(&state.state_dir.join("state.json")).map_err(AppError::from)?,
        ),
    ];
    if state.home_mode != eden_core::state::HomeMode::Nfs || last_nfs_host {
        entries.insert(1, entry(&state.launcher.path, &state.launcher.sha256));
    }
    Ok(UninstallManifest {
        manifest_version: MANIFEST_VERSION,
        machine_id: state.machine_id.clone(),
        generation,
        state_file: state.state_dir.join("state.json"),
        state_dir: state.state_dir.clone(),
        managed_roots: state.managed_roots.clone(),
        entries,
        shared_release_root,
        last_nfs_host,
    })
}

fn valid_peer_count(
    shared_root: &Path,
    current_machine: &str,
    account_home: &Path,
) -> AppResult<usize> {
    let machines = shared_root.join("machines");
    if !machines.exists() {
        return Err(AppError::new(
            ErrorKind::User,
            "NFS machine registry is unavailable",
        ));
    }
    let mut peers = 0;
    for entry in std::fs::read_dir(&machines).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not inspect NFS machine registry: {error}"),
        )
    })? {
        let entry = entry.map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not read NFS peer entry: {error}"),
            )
        })?;
        let peer_machine = entry.file_name().to_string_lossy().into_owned();
        if peer_machine == current_machine {
            continue;
        }
        let state_file = entry.path().join("state.json");
        if !state_file.exists() {
            return Err(AppError::new(
                ErrorKind::User,
                format!("unknown NFS peer state entry: {}", entry.path().display()),
            ));
        }
        let _peer =
            eden_core::state::load_peer(&state_file, &entry.path(), account_home, &peer_machine)
                .map_err(AppError::from)?;
        peers += 1;
    }
    Ok(peers)
}

fn purge_manifest(manifest: &UninstallManifest, state_dir: &Path) -> AppResult {
    for (index, entry) in manifest.entries.iter().enumerate() {
        let marker = completion_marker(state_dir, index);
        if marker.exists() || fs::symlink_metadata(&marker).is_ok() {
            verify_completion_marker(&marker, index, entry)?;
            if entry.quarantine.exists() || fs::symlink_metadata(&entry.quarantine).is_ok() {
                remove_verified_regular(&entry.quarantine, &entry.sha256)
                    .map_err(AppError::from)?;
            }
            continue;
        }
        let original_exists =
            entry.original.exists() || fs::symlink_metadata(&entry.original).is_ok();
        let quarantine_exists =
            entry.quarantine.exists() || fs::symlink_metadata(&entry.quarantine).is_ok();
        match (original_exists, quarantine_exists) {
            (true, false) => {
                let actual = sha256_file(&entry.original).map_err(AppError::from)?;
                if actual != entry.sha256 {
                    return Err(AppError::new(
                        ErrorKind::User,
                        format!(
                            "managed artifact changed; refusing to remove: {}",
                            entry.original.display()
                        ),
                    ));
                }
                quarantine(&entry.original, &entry.quarantine).map_err(AppError::from)?;
            }
            (false, true) => {}
            (true, true) => {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "both original and quarantine exist: {}",
                        entry.original.display()
                    ),
                ));
            }
            (false, false) => {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "uninstall source and quarantine are both missing without completion: {}",
                        entry.original.display()
                    ),
                ));
            }
        }
        let quarantine_hash = sha256_file(&entry.quarantine).map_err(AppError::from)?;
        if quarantine_hash != entry.sha256 {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "quarantine changed; refusing to remove: {}",
                    entry.quarantine.display()
                ),
            ));
        }
        let contents = format!(
            "uninstall-ready-v1\nindex={index}\noriginal_sha256={}\n",
            entry.sha256
        );
        atomic_write(AtomicWrite::new(&marker, contents.as_bytes(), 0o600))
            .map_err(AppError::from)?;
        remove_verified_regular(&entry.quarantine, &entry.sha256).map_err(AppError::from)?;
    }
    Ok(())
}

fn verify_completion_marker(marker: &Path, index: usize, entry: &UninstallEntry) -> AppResult {
    validate_owned_regular_file(marker).map_err(AppError::from)?;
    let contents = fs::read_to_string(marker).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read {}: {error}", marker.display()),
        )
    })?;
    let expected = format!(
        "uninstall-ready-v1\nindex={index}\noriginal_sha256={}\n",
        entry.sha256
    );
    if contents != expected {
        return Err(AppError::new(
            ErrorKind::User,
            format!("completion marker changed: {}", marker.display()),
        ));
    }
    Ok(())
}

fn remove_completion_markers(manifest: &UninstallManifest, state_dir: &Path) -> AppResult {
    for index in 0..manifest.entries.len() {
        let marker = completion_marker(state_dir, index);
        if marker.exists() {
            let hash = sha256_file(&marker).map_err(AppError::from)?;
            remove_verified_regular(&marker, &hash).map_err(AppError::from)?;
        }
    }
    Ok(())
}

fn remove_empty_managed_directories(manifest: &UninstallManifest) {
    let mut candidates = vec![
        manifest.state_dir.join("leases"),
        manifest.state_dir.clone(),
    ];
    for entry in &manifest.entries {
        if let Some(parent) = entry.original.parent() {
            candidates.push(parent.to_path_buf());
        }
    }
    for root in &manifest.managed_roots {
        candidates.push(root.clone());
        candidates.push(root.join("bin"));
        candidates.push(root.join("cache"));
    }
    candidates.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    candidates.dedup();
    for path in candidates {
        if path == manifest.state_dir
            || manifest
                .managed_roots
                .iter()
                .any(|root| path.starts_with(root))
        {
            let _ = fs::remove_dir(path);
        }
    }
}

fn validate_manifest(manifest: &UninstallManifest, state: &State) -> AppResult {
    if manifest.manifest_version != MANIFEST_VERSION {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "unsupported uninstall manifest version: {}",
                manifest.manifest_version
            ),
        ));
    }
    if manifest.generation == 0 || manifest.entries.is_empty() {
        return Err(AppError::new(
            ErrorKind::User,
            "uninstall manifest is incomplete",
        ));
    }
    if !eden_core::state::machine_id_is_safe(&manifest.machine_id)
        || manifest.machine_id != state.machine_id
        || manifest.generation != state.generation
        || manifest.managed_roots != state.managed_roots
        || manifest.state_dir != state.state_dir
        || manifest.state_file != state.state_dir.join("state.json")
    {
        return Err(AppError::new(
            ErrorKind::User,
            "uninstall manifest does not match the current runtime state",
        ));
    }
    let expected_shared_root = (state.home_mode == eden_core::state::HomeMode::Nfs)
        .then(|| state.account_home.join(".local/state/pixi-eden-nfs"));
    if manifest.shared_release_root != expected_shared_root
        || (manifest.last_nfs_host && expected_shared_root.is_none())
    {
        return Err(AppError::new(
            ErrorKind::User,
            "uninstall manifest shared release path does not match the current runtime",
        ));
    }
    if manifest.last_nfs_host {
        let shared_root = manifest.shared_release_root.as_deref().ok_or_else(|| {
            AppError::new(
                ErrorKind::User,
                "last-host uninstall manifest has no shared release root",
            )
        })?;
        if valid_peer_count(shared_root, &state.machine_id, &state.account_home)? != 0 {
            return Err(AppError::new(
                ErrorKind::User,
                "uninstall manifest cannot remove shared releases while peer machines remain",
            ));
        }
    }
    validate_canonical_path(&manifest.state_dir).map_err(AppError::from)?;
    validate_owned_directory(&manifest.state_dir).map_err(AppError::from)?;
    for root in &manifest.managed_roots {
        if !root.exists() {
            continue;
        }
        validate_owned_directory(root).map_err(AppError::from)?;
    }
    if manifest.state_file != manifest.state_dir.join("state.json") {
        return Err(AppError::new(
            ErrorKind::User,
            "uninstall manifest state path is inconsistent",
        ));
    }
    if manifest.state_dir != state_dir_from_state(state)? {
        return Err(AppError::new(
            ErrorKind::User,
            "uninstall manifest state directory is inconsistent",
        ));
    }
    for entry in &manifest.entries {
        validate_manifest_path(entry, &manifest.managed_roots)?;
    }
    Ok(())
}

fn validate_manifest_path(entry: &UninstallEntry, roots: &[PathBuf]) -> AppResult {
    for path in [&entry.original, &entry.quarantine] {
        validate_absolute_path(path).map_err(AppError::from)?;
        if !roots.iter().any(|root| path.starts_with(root)) {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "uninstall path is outside managed roots: {}",
                    path.display()
                ),
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| AppError::new(ErrorKind::User, "uninstall path has no parent"))?;
        validate_owned_directory(parent).map_err(AppError::from)?;
        if let Some(name) = path.file_name() {
            if matches!(name.to_string_lossy().as_ref(), "." | "..") {
                return Err(AppError::new(
                    ErrorKind::User,
                    "uninstall manifest contains a non-canonical path",
                ));
            }
        }
    }
    if entry.sha256.len() != 64 || !entry.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AppError::new(
            ErrorKind::User,
            "uninstall manifest contains a malformed hash",
        ));
    }
    Ok(())
}

fn state_dir_from_state(state: &State) -> AppResult<PathBuf> {
    validate_canonical_path(&state.state_dir).map_err(AppError::from)
}

fn load_manifest(path: &Path) -> AppResult<UninstallManifest> {
    validate_owned_regular_file(path).map_err(AppError::from)?;
    let serialized = fs::read(path).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read {}: {error}", path.display()),
        )
    })?;
    serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!(
                "could not decode uninstall manifest {}: {error}",
                path.display()
            ),
        )
    })
}

pub(crate) fn recover_requested_lease(
    lease_id: Option<&str>,
    assume_yes: bool,
    registry: &LeaseRegistry,
) -> AppResult {
    let Some(lease_id) = lease_id else {
        return Ok(());
    };
    if !lease_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-'))
    {
        return Err(AppError::usage("stale lease ID contains unsafe characters"));
    }
    let lease = registry
        .list()
        .map_err(AppError::from)?
        .into_iter()
        .find(|lease| lease.lease_id == lease_id)
        .ok_or_else(|| {
            AppError::new(ErrorKind::User, format!("lease was not found: {lease_id}"))
        })?;
    if !matches!(
        lease.status,
        LeaseStatus::Stale | LeaseStatus::PidReuseSuspected
    ) {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "lease {lease_id} is not safely stale (status: {:?})",
                lease.status
            ),
        ));
    }
    if !assume_yes {
        confirm_lease_recovery(lease_id, io::stdin().lock(), io::stderr())?;
    }
    registry
        .recover_stale_lease(&lease.path)
        .map_err(AppError::from)
}

fn confirm_uninstall(
    manifest: &UninstallManifest,
    mut input: impl BufRead,
    mut output: impl Write,
) -> AppResult {
    if !input_fds_are_interactive() {
        return Err(AppError::new(
            ErrorKind::User,
            "uninstall requires --yes when not interactive",
        ));
    }
    write!(
        output,
        "[pixi-eden] Remove verified generation {} resources? [y/N] ",
        manifest.generation
    )
    .and_then(|()| output.flush())
    .map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not write uninstall prompt: {error}"),
        )
    })?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not read uninstall confirmation: {error}"),
        )
    })?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(AppError::new(ErrorKind::User, "uninstall was cancelled"))
    }
}

fn confirm_lease_recovery(
    lease_id: &str,
    mut input: impl BufRead,
    mut output: impl Write,
) -> AppResult {
    if !input_fds_are_interactive() {
        return Err(AppError::new(
            ErrorKind::User,
            "stale lease recovery requires --yes when not interactive",
        ));
    }
    write!(
        output,
        "[pixi-eden] Recover verified stale lease {lease_id}? [y/N] "
    )
    .and_then(|()| output.flush())
    .map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not write lease recovery prompt: {error}"),
        )
    })?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not read lease recovery confirmation: {error}"),
        )
    })?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(AppError::new(
            ErrorKind::User,
            "stale lease recovery was cancelled",
        ))
    }
}

fn input_fds_are_interactive() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

fn quarantine_path(path: &Path, generation: u64) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(format!(".quarantine-g{generation}"));
    PathBuf::from(value)
}

fn completion_marker(state_dir: &Path, index: usize) -> PathBuf {
    state_dir.join(format!("{DONE_PREFIX}{index}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_core::state::{Artifact, HomeMode, STATE_VERSION};
    use eden_test_support::TestContext;

    fn manifest(context: &TestContext) -> UninstallManifest {
        let data = context.root().join("data");
        let state_dir = context.root().join("state/pixi-eden");
        std::fs::create_dir_all(data.join("bin")).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let original = context.write_fixture("data/bin/tool", "tool-v1");
        let state_file = state_dir.join("state.json");
        std::fs::write(&state_file, b"state-v1").unwrap();
        UninstallManifest {
            manifest_version: MANIFEST_VERSION,
            machine_id: "test-machine".to_owned(),
            generation: 1,
            state_file: state_file.clone(),
            state_dir: state_dir.clone(),
            managed_roots: vec![data, state_dir],
            entries: vec![
                UninstallEntry {
                    original: original.clone(),
                    quarantine: quarantine_path(&original, 1),
                    sha256: sha256_file(&original).unwrap(),
                },
                UninstallEntry {
                    original: state_file.clone(),
                    quarantine: quarantine_path(&state_file, 1),
                    sha256: sha256_file(&state_file).unwrap(),
                },
            ],
            shared_release_root: None,
            last_nfs_host: false,
        }
    }

    fn state_for_manifest(context: &TestContext, manifest: &UninstallManifest) -> State {
        let root = context.root();
        let artifact = |name: &str| Artifact {
            path: root.join(name),
            sha256: "0".repeat(64),
            owner_uid: eden_core::safe_fs::current_uid(),
        };
        State {
            state_version: STATE_VERSION,
            machine_id: manifest.machine_id.clone(),
            home_mode: if manifest.shared_release_root.is_some() {
                HomeMode::Nfs
            } else {
                HomeMode::Local
            },
            account_home: context.home().to_path_buf(),
            local_home: root.join("local-home"),
            data_dir: root.join("data"),
            config_dir: root.join("config"),
            state_dir: manifest.state_dir.clone(),
            pixi_home: root.join("pixi"),
            binary: artifact("binary"),
            launcher: artifact("launcher"),
            runtime_artifact: artifact("runtime"),
            pixi: artifact("pixi-bin"),
            direnv: artifact("direnv"),
            generation: manifest.generation,
            release: None,
            managed_roots: manifest.managed_roots.clone(),
        }
    }

    #[test]
    fn manifest_must_match_current_runtime_identity_and_managed_roots() {
        let context = TestContext::new();
        let manifest = manifest(&context);
        let state = state_for_manifest(&context, &manifest);

        validate_manifest(&manifest, &state).unwrap();

        let mut tampered = manifest.clone();
        tampered.machine_id = "other-machine".to_owned();
        assert!(validate_manifest(&tampered, &state).is_err());

        let mut tampered = manifest.clone();
        tampered.generation += 1;
        assert!(validate_manifest(&tampered, &state).is_err());

        let mut tampered = manifest;
        tampered.managed_roots.push(context.home().to_path_buf());
        assert!(validate_manifest(&tampered, &state).is_err());
    }

    #[test]
    fn last_host_manifest_fails_closed_for_an_unknown_peer() {
        let context = TestContext::new();
        let mut manifest = manifest(&context);
        let shared_root = context.home().join(".local/state/pixi-eden-nfs");
        let machines = shared_root.join("machines");
        let state_dir = machines.join("test-machine");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(machines.join("peer-host")).unwrap();
        let state_file = state_dir.join("state.json");
        manifest.state_file = state_file.clone();
        manifest.state_dir = state_dir.clone();
        manifest.managed_roots = vec![state_dir.clone()];
        manifest.entries = vec![UninstallEntry {
            original: state_file.clone(),
            quarantine: quarantine_path(&state_file, manifest.generation),
            sha256: "0".repeat(64),
        }];
        manifest.shared_release_root = Some(shared_root);
        manifest.last_nfs_host = true;
        let state = state_for_manifest(&context, &manifest);

        assert!(validate_manifest(&manifest, &state).is_err());
    }

    #[test]
    fn purges_only_verified_files_and_resumes_completed_steps() {
        let context = TestContext::new();
        let manifest = manifest(&context);

        purge_manifest(&manifest, &manifest.state_dir).unwrap();
        purge_manifest(&manifest, &manifest.state_dir).unwrap();

        for entry in &manifest.entries {
            assert!(!entry.original.exists());
            assert!(!entry.quarantine.exists());
        }
        assert_eq!(
            std::fs::read_dir(&manifest.state_dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(DONE_PREFIX))
                .count(),
            manifest.entries.len()
        );
        remove_completion_markers(&manifest, &manifest.state_dir).unwrap();
        remove_empty_managed_directories(&manifest);
        assert!(!manifest.state_dir.exists());
    }

    #[test]
    fn modified_original_is_preserved() {
        let context = TestContext::new();
        let manifest = manifest(&context);
        std::fs::write(&manifest.entries[0].original, b"modified").unwrap();

        assert!(purge_manifest(&manifest, &manifest.state_dir).is_err());

        assert_eq!(
            std::fs::read(&manifest.entries[0].original).unwrap(),
            b"modified"
        );
        assert!(!manifest.entries[0].quarantine.exists());
    }

    #[test]
    fn incomplete_resume_without_completion_marker_fails_closed() {
        let context = TestContext::new();
        let manifest = manifest(&context);
        std::fs::remove_file(&manifest.entries[0].original).unwrap();

        assert!(purge_manifest(&manifest, &manifest.state_dir).is_err());
    }

    #[test]
    fn last_host_cleanup_is_deferred_until_shared_lock_release() {
        let context = TestContext::new();
        let shared_root = context.home().join(".local/state/pixi-eden-nfs");
        let state_dir = shared_root.join("machines/test-machine");
        std::fs::create_dir_all(&state_dir).unwrap();
        let state_file = state_dir.join("state.json");
        let mut manifest = manifest(&context);
        manifest.state_file = state_file.clone();
        manifest.state_dir = state_dir.clone();
        manifest.managed_roots = vec![state_dir.clone()];
        manifest.entries = vec![UninstallEntry {
            original: state_file.clone(),
            quarantine: quarantine_path(&state_file, manifest.generation),
            sha256: "0".repeat(64),
        }];
        manifest.shared_release_root = Some(shared_root.clone());
        manifest.last_nfs_host = true;
        std::fs::write(
            state_dir.join(FINALIZED_NAME),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let lock = crate::nfs::acquire_operation_lock(&shared_root).unwrap();

        let state = state_for_manifest(&context, &manifest);
        let result = uninstall_locked(
            &UninstallArgs {
                yes: true,
                force_stale_lease: None,
            },
            &state_dir,
            &state,
        )
        .unwrap();

        assert_eq!(result.shared_cleanup_root, Some(shared_root.clone()));
        assert!(shared_root.exists());
        crate::nfs::remove_last_shared(&shared_root).unwrap();
        lock.release().unwrap();
        assert!(!shared_root.exists());
    }
}
