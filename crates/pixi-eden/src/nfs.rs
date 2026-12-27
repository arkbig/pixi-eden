use eden_core::atomic::{AtomicWrite, atomic_write};
use eden_core::lock::{LockKind, LockStatus, ShortLock, recover_stale_lock};
use eden_core::safe_fs::{ensure_owned_directory, validate_owned_regular_file};
use eden_core::state::sha256_file;
use eden_core::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const FORMAT: &str = "pixi-eden-rust-release-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    format: String,
    version: String,
    target_os: String,
    target_arch: String,
    binary_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedRelease {
    pub current_version: String,
    pub current_manifest_sha256: String,
    pub release_dir: PathBuf,
}

#[cfg(test)]
fn publish(shared_root: &Path, version: &str, cli: &[u8]) -> AppResult<SharedRelease> {
    let operation_lock = acquire_operation_lock(shared_root)?;
    let result = publish_under_operation_lock(shared_root, version, cli);
    match (result, operation_lock.release()) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(original), Ok(())) => Err(original),
        (Ok(_), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("release operation completed but operation lock release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; NFS operation lock release also failed: {release}"),
        )),
    }
}

pub fn publish_under_operation_lock(
    shared_root: &Path,
    version: &str,
    cli: &[u8],
) -> AppResult<SharedRelease> {
    ensure_owned_directory(shared_root).map_err(AppError::from)?;
    let release_store = shared_root.join("releases");
    let lock_path = shared_root.join(".publish.lock");
    ensure_owned_directory(&release_store).map_err(AppError::from)?;
    let lock = acquire_publish_lock(&lock_path)?;
    let result = publish_locked(shared_root, &release_store, version, cli);
    match (result, lock.release()) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(original), Ok(())) => Err(original),
        (Ok(_), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("release published but lock release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; publish lock release also failed: {release}"),
        )),
    }
}

fn publish_locked(
    shared_root: &Path,
    release_store: &Path,
    version: &str,
    cli: &[u8],
) -> AppResult<SharedRelease> {
    validate_release_version(version)?;
    let current_path = shared_root.join("current.json");
    match fs::symlink_metadata(&current_path) {
        Ok(_) => {
            let current = read_current(shared_root)?;
            if current.current_version == version {
                let current_binary = current.release_dir.join("pixi-eden");
                if fs::read(&current_binary).map_err(|error| {
                    AppError::new(
                        ErrorKind::System,
                        format!("could not read {}: {error}", current_binary.display()),
                    )
                })? != cli
                {
                    return Err(AppError::new(
                        ErrorKind::User,
                        format!(
                            "shared release version {version} already exists with a different manifest"
                        ),
                    ));
                }
                return Ok(current);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(AppError::new(
                ErrorKind::System,
                format!(
                    "could not inspect current NFS release {}: {error}",
                    current_path.display()
                ),
            ));
        }
    }
    let binary_hash = sha256_bytes(cli);
    let release_dir = release_store.join(format!("{version}-{binary_hash}"));
    let manifest = ReleaseManifest {
        format: FORMAT.to_owned(),
        version: version.to_owned(),
        target_os: std::env::consts::OS.to_owned(),
        target_arch: std::env::consts::ARCH.to_owned(),
        binary_sha256: binary_hash,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode NFS release manifest: {error}"),
        )
    })?;
    if release_dir.exists() {
        validate_release(&release_dir, cli)?;
    } else {
        let stage = shared_root.join(format!(
            ".stage-{}-{}",
            std::process::id(),
            release_dir.file_name().unwrap().to_string_lossy()
        ));
        ensure_owned_directory(&stage).map_err(AppError::from)?;
        atomic_write(AtomicWrite::new(&stage.join("pixi-eden"), cli, 0o755))
            .map_err(AppError::from)?;
        atomic_write(AtomicWrite::new(
            &stage.join("manifest.json"),
            &manifest_bytes,
            0o600,
        ))
        .map_err(AppError::from)?;
        fs::rename(&stage, &release_dir).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!(
                    "could not promote immutable NFS release {}: {error}",
                    release_dir.display()
                ),
            )
        })?;
        validate_release(&release_dir, cli)?;
    }
    let manifest_path = release_dir.join("manifest.json");
    let manifest_hash = sha256_file(&manifest_path).map_err(AppError::from)?;
    let selected = SharedRelease {
        current_version: version.to_owned(),
        current_manifest_sha256: manifest_hash,
        release_dir,
    };
    atomic_write(AtomicWrite::new(
        &current_path,
        &serde_json::to_vec_pretty(&selected).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not encode current NFS release: {error}"),
            )
        })?,
        0o600,
    ))
    .map_err(AppError::from)?;
    let mut backup = current_path.as_os_str().to_os_string();
    backup.push(".bak");
    let backup = PathBuf::from(backup);
    if backup.exists() {
        let hash = sha256_file(&backup).map_err(AppError::from)?;
        eden_core::atomic::remove_verified_regular(&backup, &hash).map_err(AppError::from)?;
    }
    Ok(selected)
}

pub fn read_current(shared_root: &Path) -> AppResult<SharedRelease> {
    let canonical_root = shared_root.canonicalize().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not canonicalize NFS shared root {}: {error}",
                shared_root.display()
            ),
        )
    })?;
    let release_store = canonical_root.join("releases");
    let canonical_release_store = release_store.canonicalize().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not canonicalize NFS release store {}: {error}",
                release_store.display()
            ),
        )
    })?;
    if canonical_release_store != release_store {
        return Err(AppError::new(
            ErrorKind::User,
            "NFS release store is not a canonical directory",
        ));
    }
    let path = shared_root.join("current.json");
    validate_owned_regular_file(&path).map_err(AppError::from)?;
    let selected: SharedRelease = serde_json::from_slice(&fs::read(&path).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read {}: {error}", path.display()),
        )
    })?)
    .map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid NFS current release {}: {error}", path.display()),
        )
    })?;
    let canonical_release_dir = selected.release_dir.canonicalize().map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!(
                "invalid NFS current release directory {}: {error}",
                selected.release_dir.display()
            ),
        )
    })?;
    if canonical_release_dir != selected.release_dir
        || canonical_release_dir.parent() != Some(canonical_release_store.as_path())
    {
        return Err(AppError::new(
            ErrorKind::User,
            "NFS current release directory is outside the canonical release store",
        ));
    }
    let manifest_path = selected.release_dir.join("manifest.json");
    let actual = sha256_file(&manifest_path).map_err(AppError::from)?;
    if actual != selected.current_manifest_sha256 {
        return Err(AppError::new(
            ErrorKind::User,
            "NFS current release manifest hash mismatch",
        ));
    }
    let manifest = validate_release_binary(
        &selected.release_dir,
        &selected.release_dir.join("pixi-eden"),
    )?;
    let expected_release_name = format!("{}-{}", manifest.version, manifest.binary_sha256);
    if selected.current_version != manifest.version
        || selected
            .release_dir
            .file_name()
            .and_then(|name| name.to_str())
            != Some(expected_release_name.as_str())
    {
        return Err(AppError::new(
            ErrorKind::User,
            "NFS current release path or version does not match its manifest",
        ));
    }
    Ok(selected)
}

pub fn prune(shared_root: &Path, account_home: &Path, keep: usize) -> AppResult<Vec<PathBuf>> {
    let operation_lock = acquire_operation_lock(shared_root)?;
    let result = (|| {
        let release_store = shared_root.join("releases");
        let current = read_current(shared_root)?;
        let publish_lock = acquire_publish_lock(&shared_root.join(".publish.lock"))?;
        let result = prune_locked(shared_root, account_home, &release_store, &current, keep);
        match (result, publish_lock.release()) {
            (Ok(result), Ok(())) => Ok(result),
            (Err(original), Ok(())) => Err(original),
            (Ok(_), Err(release)) => Err(AppError::new(
                ErrorKind::System,
                format!("prune completed but publish lock release failed: {release}"),
            )),
            (Err(original), Err(release)) => Err(AppError::new(
                original.kind(),
                format!("{original}; publish lock release also failed: {release}"),
            )),
        }
    })();
    match (result, operation_lock.release()) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(original), Ok(())) => Err(original),
        (Ok(_), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("prune operation completed but operation lock release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; NFS operation lock release also failed: {release}"),
        )),
    }
}

pub fn known_release_has_binary(shared_root: &Path, expected_sha256: &str) -> AppResult<bool> {
    let release_store = shared_root.join("releases");
    if !release_store.exists() {
        return Ok(false);
    }
    for entry in fs::read_dir(&release_store).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not inspect NFS release store: {error}"),
        )
    })? {
        let entry = entry.map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not read NFS release entry: {error}"),
            )
        })?;
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let binary = entry.path().join("pixi-eden");
        if validate_release_binary(&entry.path(), &binary).is_ok()
            && sha256_file(&binary).map_err(AppError::from)? == expected_sha256
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn remove_last_shared(shared_root: &Path) -> AppResult {
    let machines = shared_root.join("machines");
    if machines.exists() {
        for entry in fs::read_dir(&machines).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not inspect final machine registry: {error}"),
            )
        })? {
            let entry = entry.map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not read final machine entry: {error}"),
                )
            })?;
            if entry.path().join("state.json").exists() {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "shared NFS registry still has a valid peer: {}",
                        entry.path().display()
                    ),
                ));
            }
            if fs::read_dir(entry.path())
                .map_err(|error| {
                    AppError::new(
                        ErrorKind::System,
                        format!("could not inspect finalized machine directory: {error}"),
                    )
                })?
                .next()
                .is_some()
            {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "finalized machine directory contains unmanaged entries: {}",
                        entry.path().display()
                    ),
                ));
            }
            fs::remove_dir(entry.path()).map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not remove finalized peer entry: {error}"),
                )
            })?;
        }
    }
    let publish_lock = shared_root.join(".publish.lock");
    if publish_lock.exists() || fs::symlink_metadata(&publish_lock).is_ok() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "refusing to remove shared NFS root while publish lock exists: {}",
                publish_lock.display()
            ),
        ));
    }
    let current_path = shared_root.join("current.json");
    if current_path.exists() {
        let hash = sha256_file(&current_path).map_err(AppError::from)?;
        eden_core::atomic::remove_verified_regular(&current_path, &hash).map_err(AppError::from)?;
    }
    let release_store = shared_root.join("releases");
    if release_store.exists() {
        for entry in fs::read_dir(&release_store).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not inspect release store: {error}"),
            )
        })? {
            let entry = entry.map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not read release entry: {error}"),
                )
            })?;
            validate_release_binary(&entry.path(), &entry.path().join("pixi-eden"))?;
            for artifact in ["pixi-eden", "manifest.json"] {
                fs::remove_file(entry.path().join(artifact)).map_err(|error| {
                    AppError::new(
                        ErrorKind::System,
                        format!("could not remove shared release artifact: {error}"),
                    )
                })?;
            }
            fs::remove_dir(entry.path()).map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not remove shared release: {error}"),
                )
            })?;
        }
    }
    let _ = fs::remove_dir(release_store);
    let _ = fs::remove_dir(machines);
    fs::remove_dir(shared_root).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not remove empty shared NFS root {}: {error}",
                shared_root.display()
            ),
        )
    })
}

fn prune_locked(
    shared_root: &Path,
    account_home: &Path,
    release_store: &Path,
    current: &SharedRelease,
    keep: usize,
) -> AppResult<Vec<PathBuf>> {
    let current_recheck = read_current(shared_root)?;
    if current_recheck != *current {
        return Err(AppError::new(
            ErrorKind::User,
            "NFS current release changed during prune",
        ));
    }
    let live_releases = live_release_versions(shared_root, account_home)?;
    let mut entries: Vec<_> = fs::read_dir(release_store)
        .map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not list NFS release store: {error}"),
            )
        })?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| entry.path() != current.release_dir)
        .map(|entry| {
            let metadata = entry.metadata()?;
            Ok::<_, std::io::Error>((entry.path(), metadata.modified()?))
        })
        .collect::<Result<_, _>>()
        .map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not inspect NFS releases: {error}"),
            )
        })?;
    entries.sort_by_key(|(_, modified)| *modified);
    entries.reverse();
    let mut removed = Vec::new();
    for (index, (candidate, _)) in entries.into_iter().enumerate() {
        validate_release_binary(&candidate, &candidate.join("pixi-eden"))?;
        let manifest: ReleaseManifest = serde_json::from_slice(
            &fs::read(candidate.join("manifest.json")).map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not read {}: {error}", candidate.display()),
                )
            })?,
        )
        .map_err(|error| {
            AppError::new(
                ErrorKind::User,
                format!("invalid NFS release manifest: {error}"),
            )
        })?;
        if index < keep || live_releases.contains(&manifest.version) {
            continue;
        }
        let quarantine = shared_root.join(format!(
            ".prune-{}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            candidate.file_name().unwrap().to_string_lossy()
        ));
        fs::rename(&candidate, &quarantine).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not quarantine {}: {error}", candidate.display()),
            )
        })?;
        validate_release_binary(&quarantine, &quarantine.join("pixi-eden"))?;
        let binary_hash = sha256_file(&quarantine.join("pixi-eden")).map_err(AppError::from)?;
        let manifest_hash =
            sha256_file(&quarantine.join("manifest.json")).map_err(AppError::from)?;
        eden_core::atomic::remove_verified_regular(&quarantine.join("pixi-eden"), &binary_hash)
            .map_err(AppError::from)?;
        eden_core::atomic::remove_verified_regular(
            &quarantine.join("manifest.json"),
            &manifest_hash,
        )
        .map_err(AppError::from)?;
        fs::remove_dir(&quarantine).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not purge quarantined release: {error}"),
            )
        })?;
        removed.push(candidate);
    }
    Ok(removed)
}

fn live_release_versions(shared_root: &Path, account_home: &Path) -> AppResult<Vec<String>> {
    let machines = shared_root.join("machines");
    if !machines.exists() {
        return Ok(Vec::new());
    }
    let mut versions = Vec::new();
    for entry in fs::read_dir(&machines).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not inspect machine registry: {error}"),
        )
    })? {
        let entry = entry.map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not read machine registry entry: {error}"),
            )
        })?;
        let machine_id = entry.file_name().to_string_lossy().into_owned();
        let state_file = entry.path().join("state.json");
        if !state_file.exists() {
            return Err(AppError::new(
                ErrorKind::User,
                format!("unknown peer state entry: {}", entry.path().display()),
            ));
        }
        let state =
            eden_core::state::load_peer(&state_file, &entry.path(), account_home, &machine_id)
                .map_err(AppError::from)?;
        let lease_dir = entry.path().join("leases");
        let has_active_lease = lease_dir.exists()
            && fs::read_dir(&lease_dir)
                .map_err(|error| {
                    AppError::new(
                        ErrorKind::System,
                        format!("could not inspect peer leases: {error}"),
                    )
                })?
                .filter_map(Result::ok)
                .any(|item| {
                    let name = item.file_name();
                    let name = name.to_string_lossy();
                    (name.starts_with("lease-") && name.ends_with(".json"))
                        || name == ".deleting.json"
                });
        if has_active_lease {
            if let Some(release) = state.release.as_ref() {
                if let Some(shared_version) = release.shared_release_version.as_ref() {
                    versions.push(shared_version.clone());
                }
                versions.push(release.local_payload_version.clone());
            }
        }
    }
    Ok(versions)
}

fn validate_release(release_dir: &Path, expected_cli: &[u8]) -> AppResult {
    let binary = release_dir.join("pixi-eden");
    let manifest = validate_release_binary(release_dir, &binary)?;
    let expected_name = format!("{}-{}", manifest.version, manifest.binary_sha256);
    if release_dir.file_name().and_then(|name| name.to_str()) != Some(expected_name.as_str()) {
        return Err(AppError::new(
            ErrorKind::User,
            format!("invalid immutable release path: {}", release_dir.display()),
        ));
    }
    if fs::read(&binary).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read {}: {error}", binary.display()),
        )
    })? != expected_cli
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!("immutable release differs for {}", release_dir.display()),
        ));
    }
    Ok(())
}

fn validate_release_binary(release_dir: &Path, binary: &Path) -> AppResult<ReleaseManifest> {
    validate_owned_regular_file(binary).map_err(AppError::from)?;
    let manifest_path = release_dir.join("manifest.json");
    validate_owned_regular_file(&manifest_path).map_err(AppError::from)?;
    let manifest: ReleaseManifest =
        serde_json::from_slice(&fs::read(&manifest_path).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not read {}: {error}", manifest_path.display()),
            )
        })?)
        .map_err(|error| {
            AppError::new(
                ErrorKind::User,
                format!("invalid release manifest: {error}"),
            )
        })?;
    validate_release_version(&manifest.version)?;
    if manifest.format != FORMAT
        || manifest.target_os != std::env::consts::OS
        || manifest.target_arch != std::env::consts::ARCH
        || manifest.binary_sha256 != sha256_file(binary).map_err(AppError::from)?
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!("invalid immutable release: {}", release_dir.display()),
        ));
    }
    Ok(manifest)
}

fn validate_release_version(version: &str) -> AppResult {
    if version.is_empty()
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!("invalid NFS release version: {version}"),
        ));
    }
    Ok(())
}

fn acquire_publish_lock(path: &Path) -> AppResult<ShortLock> {
    acquire_shared_lock(path, LockKind::Publish)
}

pub fn acquire_operation_lock(shared_root: &Path) -> AppResult<ShortLock> {
    let parent = shared_root.parent().ok_or_else(|| {
        AppError::new(
            ErrorKind::User,
            "shared NFS root must have a containing directory",
        )
    })?;
    ensure_owned_directory(parent).map_err(AppError::from)?;
    acquire_shared_lock(
        &parent.join(".pixi-eden-nfs-operation.lock"),
        LockKind::Operation,
    )
}

fn acquire_shared_lock(path: &Path, kind: LockKind) -> AppResult<ShortLock> {
    match ShortLock::acquire(path, kind, "nfs-shared") {
        Ok(lock) => Ok(lock),
        Err(eden_core::lock::LockError::Unavailable {
            status: LockStatus::Stale,
            ..
        }) => {
            recover_stale_lock(path).map_err(AppError::from)?;
            ShortLock::acquire(path, kind, "nfs-shared").map_err(AppError::from)
        }
        Err(error) => Err(AppError::from(error)),
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;

    #[test]
    fn publishes_and_reuses_immutable_release() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let first = publish(&shared, "0.10.0", b"binary-v1").unwrap();
        let second = publish(&shared, "0.10.0", b"binary-v1").unwrap();

        assert_eq!(first, second);
        assert_eq!(
            fs::read(first.release_dir.join("pixi-eden")).unwrap(),
            b"binary-v1"
        );
        assert_eq!(read_current(&shared).unwrap(), first);
    }

    #[test]
    fn rejects_same_version_different_binary() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        publish(&shared, "0.10.0", b"binary-v1").unwrap();

        assert!(publish(&shared, "0.10.0", b"binary-v2").is_err());
    }

    #[test]
    fn locked_publish_rechecks_same_version_identity() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let first = publish(&shared, "0.10.0", b"binary-v1").unwrap();

        let error =
            publish_locked(&shared, &shared.join("releases"), "0.10.0", b"binary-v2").unwrap_err();

        assert!(error.to_string().contains("different manifest"));
        assert_eq!(read_current(&shared).unwrap(), first);
    }

    #[test]
    fn current_corruption_fails_closed() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let release = publish(&shared, "0.10.0", b"binary-v1").unwrap();
        std::fs::write(release.release_dir.join("manifest.json"), b"{}").unwrap();

        assert!(read_current(&shared).is_err());
    }

    #[test]
    fn publish_does_not_replace_a_corrupt_current_pointer() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        publish(&shared, "0.10.0", b"binary-v1").unwrap();
        std::fs::write(shared.join("current.json"), b"{}").unwrap();

        assert!(publish(&shared, "0.11.0", b"binary-v2").is_err());
        assert_eq!(fs::read(shared.join("current.json")).unwrap(), b"{}");
    }

    #[test]
    fn current_release_must_be_a_canonical_child_with_matching_version() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let release = publish(&shared, "0.10.0", b"binary-v1").unwrap();
        let current_path = shared.join("current.json");

        let mut selected = release.clone();
        selected.release_dir = context.root().join("outside");
        std::fs::write(&current_path, serde_json::to_vec(&selected).unwrap()).unwrap();
        assert!(read_current(&shared).is_err());

        selected = release;
        selected.current_version = "0.11.0".to_owned();
        std::fs::write(&current_path, serde_json::to_vec(&selected).unwrap()).unwrap();
        assert!(read_current(&shared).is_err());
    }

    #[test]
    fn prune_keeps_current_and_retain_count() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        publish(&shared, "0.8.0", b"old").unwrap();
        let middle = publish(&shared, "0.9.0", b"middle").unwrap();
        let current = publish(&shared, "0.10.0", b"current").unwrap();

        let removed = prune(&shared, context.home(), 1).unwrap();

        assert_eq!(removed.len(), 1);
        assert!(middle.release_dir.exists());
        assert!(current.release_dir.exists());
        assert!(read_current(&shared).unwrap().release_dir == current.release_dir);
    }

    #[test]
    fn prune_rejects_unknown_peer_registry_entry() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        publish(&shared, "0.10.0", b"current").unwrap();
        std::fs::create_dir_all(shared.join("machines/unknown")).unwrap();

        assert!(prune(&shared, context.home(), 0).is_err());
    }

    #[test]
    fn prune_protects_remote_peer_live_lease_without_touching_peer_local_home() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let old = publish(&shared, "0.9.0", b"old-binary").unwrap();
        let current = publish(&shared, "0.10.0", b"current-binary").unwrap();
        let peer_dir = shared.join("machines/peer-b");
        std::fs::create_dir_all(peer_dir.join("leases")).unwrap();
        let peer_local = PathBuf::from("/remote-host-only-local-home");
        let peer_data = peer_local.join(".local/share/pixi-eden");
        let peer_config = peer_local.join(".local/config/pixi-eden");
        let peer_pixi = peer_data.join("pixi");
        let hash = "b".repeat(64);
        let mk = |path: PathBuf| eden_core::state::Artifact {
            path,
            sha256: hash.clone(),
            owner_uid: eden_core::safe_fs::current_uid(),
        };
        let peer_state = eden_core::state::State {
            state_version: eden_core::state::STATE_VERSION,
            machine_id: "peer-b".to_owned(),
            home_mode: eden_core::state::HomeMode::Nfs,
            account_home: context.home().to_path_buf(),
            local_home: peer_local.clone(),
            data_dir: peer_data.clone(),
            config_dir: peer_config.clone(),
            state_dir: peer_dir.clone(),
            pixi_home: peer_pixi.clone(),
            binary: mk(peer_data.join("bin/pixi-eden")),
            launcher: mk(context.home().join(".local/bin/pixi-eden")),
            runtime_artifact: mk(peer_config.join("runtime.json")),
            pixi: mk(peer_pixi.join("bin/pixi")),
            direnv: mk(peer_pixi.join("bin/direnv")),
            generation: 1,
            release: Some(eden_core::state::ReleaseMetadata {
                shared_release_version: Some("0.9.0".to_owned()),
                local_payload_version: "0.9.0".to_owned(),
            }),
            managed_roots: vec![
                peer_data,
                peer_config,
                peer_dir.clone(),
                peer_pixi,
                context.home().join(".local/bin"),
            ],
        };
        std::fs::write(
            peer_dir.join("state.json"),
            serde_json::to_vec_pretty(&peer_state).unwrap(),
        )
        .unwrap();
        std::fs::write(peer_dir.join("leases/lease-peer-1.json"), b"{}").unwrap();

        let removed = prune(&shared, context.home(), 0).unwrap();

        assert!(removed.is_empty());
        assert!(old.release_dir.exists());
        assert!(current.release_dir.exists());
    }
}
