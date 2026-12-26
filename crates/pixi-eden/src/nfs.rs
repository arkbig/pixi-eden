use eden_core::atomic::{AtomicWrite, atomic_write};
use eden_core::lock::{LockKind, LockStatus, ShortLock, recover_stale_lock};
use eden_core::safe_fs::{ensure_owned_directory, validate_owned_regular_file};
use eden_core::state::sha256_file;
use eden_core::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const FORMAT: &str = "pixi-eden-rust-release-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    format: String,
    version: String,
    binary_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedRelease {
    pub current_version: String,
    pub current_manifest_sha256: String,
    pub release_dir: PathBuf,
}

pub fn publish(shared_root: &Path, version: &str, cli: &[u8]) -> AppResult<SharedRelease> {
    if let Ok(current) = read_current(shared_root) {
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
    let binary_hash = sha256_bytes(cli);
    let release_dir = release_store.join(format!("{version}-{binary_hash}"));
    let manifest = ReleaseManifest {
        format: FORMAT.to_owned(),
        version: version.to_owned(),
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
        &shared_root.join("current.json"),
        &serde_json::to_vec_pretty(&selected).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not encode current NFS release: {error}"),
            )
        })?,
        0o600,
    ))
    .map_err(AppError::from)?;
    Ok(selected)
}

pub fn read_current(shared_root: &Path) -> AppResult<SharedRelease> {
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
    let manifest_path = selected.release_dir.join("manifest.json");
    let actual = sha256_file(&manifest_path).map_err(AppError::from)?;
    if actual != selected.current_manifest_sha256 {
        return Err(AppError::new(
            ErrorKind::User,
            "NFS current release manifest hash mismatch",
        ));
    }
    validate_release_binary(
        &selected.release_dir,
        &selected.release_dir.join("pixi-eden"),
    )?;
    Ok(selected)
}

fn validate_release(release_dir: &Path, expected_cli: &[u8]) -> AppResult {
    let binary = release_dir.join("pixi-eden");
    validate_release_binary(release_dir, &binary)?;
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

fn validate_release_binary(release_dir: &Path, binary: &Path) -> AppResult {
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
    if manifest.format != FORMAT
        || manifest.binary_sha256 != sha256_file(binary).map_err(AppError::from)?
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!("invalid immutable release: {}", release_dir.display()),
        ));
    }
    Ok(())
}

fn acquire_publish_lock(path: &Path) -> AppResult<ShortLock> {
    match ShortLock::acquire(path, LockKind::Publish, "publish") {
        Ok(lock) => Ok(lock),
        Err(eden_core::lock::LockError::Unavailable {
            status: LockStatus::Stale,
            ..
        }) => {
            recover_stale_lock(path).map_err(AppError::from)?;
            ShortLock::acquire(path, LockKind::Publish, "publish").map_err(AppError::from)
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
    fn current_corruption_fails_closed() {
        let context = TestContext::new();
        let shared = context.root().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let release = publish(&shared, "0.10.0", b"binary-v1").unwrap();
        std::fs::write(release.release_dir.join("manifest.json"), b"{}").unwrap();

        assert!(read_current(&shared).is_err());
    }
}
