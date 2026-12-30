use crate::paths::Installation;
use eden_core::atomic::{
    AtomicWrite, TEMPORARY_PREFIX, atomic_write, atomic_write_many, remove_verified_regular,
    restore_verified_backup,
};
use eden_core::safe_fs::{read_owned_file, try_path_is_occupied, validate_owned_directory};
use eden_core::state::{sha256_bytes, sha256_file, sha256_is_well_formed, validate_managed_path};
use eden_core::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const TRANSACTION_VERSION: u32 = 1;

/// A self-describing journal that lets a later process undo or finish a crashed commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transaction {
    version: u32,
    phase: Phase,
    managed_roots: Vec<PathBuf>,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Files are being replaced; recovery restores the originals.
    Commit,
    /// The new files are verified; recovery only discards the backups.
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: PathBuf,
    /// The hash found on disk, or `None` when the file did not exist.
    original_sha256: Option<String>,
    replacement_sha256: String,
}

/// Replace several managed files so that a failure or a crash leaves all or none of them changed.
pub fn commit(
    installation: &Installation,
    managed_roots: &[PathBuf],
    writes: &[AtomicWrite<'_>],
    verify: impl FnOnce() -> AppResult,
) -> AppResult {
    let mut transaction = Transaction {
        version: TRANSACTION_VERSION,
        phase: Phase::Commit,
        managed_roots: managed_roots.to_vec(),
        entries: writes
            .iter()
            .map(|write| {
                Ok(Entry {
                    path: write.path().to_path_buf(),
                    original_sha256: if try_path_is_occupied(write.path())? {
                        Some(sha256_file(write.path())?)
                    } else {
                        None
                    },
                    replacement_sha256: sha256_bytes(write.contents()),
                })
            })
            .collect::<AppResult<_>>()?,
    };
    transaction.validate()?;
    // Recovery takes a file at a backup path for its own as soon as the journal exists.
    for entry in &transaction.entries {
        let backup = backup_path(&entry.path);
        if try_path_is_occupied(&backup)? {
            return Err(AppError::new(
                ErrorKind::User,
                format!("move this file away first: {}", backup.display()),
            ));
        }
    }
    transaction.store(installation)?;
    let committed = atomic_write_many(writes, backup_path)
        .map_err(AppError::from)
        .and_then(|()| verify());
    if let Err(original) = committed {
        return Err(match recover(installation, None) {
            Ok(_) => original,
            Err(recovery) => AppError::new(
                original.kind(),
                format!(
                    "{}; restoring the previous files also failed: {}",
                    original.message(),
                    recovery.message()
                ),
            ),
        });
    }
    transaction.phase = Phase::Cleanup;
    transaction.store(installation)?;
    recover(installation, None).map(|_| ())
}

/// The backup of a managed file, named so that it cannot be mistaken for one of the user.
pub fn backup_path(path: &Path) -> PathBuf {
    let name = path.file_name().expect("managed files have a name");
    path.with_file_name(format!(".{}.pixi-eden-backup", name.to_string_lossy()))
}

/// Whether the files of an install are being replaced, or were when it was interrupted.
///
/// Recovery takes these files back, so nothing may start using them.
pub fn is_committing(installation: &Installation) -> AppResult<bool> {
    let path = installation.transaction_file();
    match read_owned_file(&path) {
        Ok(serialized) => Ok(decode(&path, &serialized)?.phase == Phase::Commit),
        // The install may finish at any moment.
        Err(_) if !try_path_is_occupied(&path)? => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn decode(path: &Path, serialized: &[u8]) -> AppResult<Transaction> {
    serde_json::from_slice(serialized).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid install transaction {}: {error}", path.display()),
        )
    })
}

/// Bring the files of an interrupted commit back to a consistent set.
///
/// Returns whether the commit had only its backups left to discard, so that the new files stay.
///
/// `install.sh` may have replaced the launcher since the interruption. A file that equals the
/// running program is therefore left alone.
pub fn recover(installation: &Installation, running_sha256: Option<&str>) -> AppResult<bool> {
    let path = installation.transaction_file();
    if !try_path_is_occupied(&path)? {
        return Ok(false);
    }
    let serialized = read_owned_file(&path)?;
    let transaction = decode(&path, &serialized)?;
    transaction.validate()?;
    for entry in &transaction.entries {
        match transaction.phase {
            Phase::Commit => entry.restore(running_sha256)?,
            Phase::Cleanup => entry.discard_backup()?,
        }
        // Processes that wait for the operation lock use temporary files in the state directory.
        let parent = entry.path.parent().expect("managed files have a parent");
        if parent != installation.state_dir {
            remove_temporary_files(parent);
        }
    }
    remove_verified_regular(&path, &sha256_bytes(&serialized))?;
    Ok(transaction.phase == Phase::Cleanup)
}

/// Remove files that a crash left in the middle of an atomic write.
pub fn remove_temporary_files(directory: &Path) {
    if validate_owned_directory(directory).is_err() {
        return;
    }
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let is_temporary = entry
            .file_name()
            .to_string_lossy()
            .starts_with(TEMPORARY_PREFIX);
        if is_temporary && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl Transaction {
    fn validate(&self) -> AppResult {
        if self.version != TRANSACTION_VERSION {
            return Err(AppError::new(
                ErrorKind::User,
                format!("unsupported install transaction version: {}", self.version),
            ));
        }
        for entry in &self.entries {
            validate_managed_path(&entry.path, &self.managed_roots)?;
            if !entry
                .original_sha256
                .iter()
                .chain([&entry.replacement_sha256])
                .all(|hash| sha256_is_well_formed(hash))
            {
                return Err(AppError::new(
                    ErrorKind::User,
                    "install transaction contains a malformed hash",
                ));
            }
        }
        Ok(())
    }

    fn store(&self, installation: &Installation) -> AppResult {
        let serialized = to_json(self)?;
        Ok(atomic_write(AtomicWrite::new(
            &installation.transaction_file(),
            &serialized,
            0o600,
        ))?)
    }
}

impl Entry {
    fn restore(&self, running_sha256: Option<&str>) -> AppResult {
        if let Some(running) = running_sha256 {
            if running != self.replacement_sha256 && matches_hash(&self.path, running)? {
                return self.discard_backup();
            }
        }
        let Some(original) = &self.original_sha256 else {
            if try_path_is_occupied(&self.path)? {
                remove_verified_regular(&self.path, &self.replacement_sha256)?;
            }
            return Ok(());
        };
        let backup = backup_path(&self.path);
        if try_path_is_occupied(&backup)? {
            restore_verified_backup(
                &self.path,
                &backup,
                original,
                Some(&self.replacement_sha256),
            )?;
        } else if !matches_hash(&self.path, original)? {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "cannot restore {}: it changed and its backup is missing",
                    self.path.display()
                ),
            ));
        }
        Ok(())
    }

    fn discard_backup(&self) -> AppResult {
        let backup = backup_path(&self.path);
        if let Some(original) = &self.original_sha256 {
            if try_path_is_occupied(&backup)? {
                remove_verified_regular(&backup, original)?;
            }
        }
        Ok(())
    }
}

fn matches_hash(path: &Path, expected: &str) -> AppResult<bool> {
    Ok(try_path_is_occupied(path)? && sha256_file(path)? == expected)
}

pub fn to_json(value: &impl Serialize) -> AppResult<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode managed data: {error}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;

    struct Fixture {
        context: TestContext,
        installation: Installation,
        replaced: PathBuf,
        created: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let context = TestContext::new();
            let installation = Installation::new(context.root().join("state"));
            fs::create_dir(&installation.state_dir).unwrap();
            let replaced = context.write_fixture("data/replaced", "old");
            let created = context.root().join("data/created");
            Self {
                context,
                installation,
                replaced,
                created,
            }
        }

        fn commit(&self, verify: impl FnOnce() -> AppResult) -> AppResult {
            commit(
                &self.installation,
                &[self.context.root().join("data")],
                &[
                    AtomicWrite::new(&self.replaced, b"new", 0o600),
                    AtomicWrite::new(&self.created, b"new", 0o600),
                ],
                verify,
            )
        }

        fn assert_settled(&self, replaced: &str, created: bool) {
            assert_eq!(fs::read_to_string(&self.replaced).unwrap(), replaced);
            assert_eq!(self.created.exists(), created);
            assert!(!backup_path(&self.replaced).exists());
            assert!(!self.installation.transaction_file().exists());
        }
    }

    #[test]
    fn a_verified_commit_leaves_only_the_new_files() {
        let fixture = Fixture::new();
        fixture.commit(|| Ok(())).unwrap();
        fixture.assert_settled("new", true);
    }

    #[test]
    fn a_rejected_commit_restores_the_previous_files() {
        let fixture = Fixture::new();
        let error = fixture
            .commit(|| Err(AppError::new(ErrorKind::User, "rejected")))
            .unwrap_err();
        assert_eq!(error.message(), "rejected");
        fixture.assert_settled("old", false);
    }

    #[test]
    fn a_crash_is_undone_before_and_finished_after_verification() {
        for (finished, replaced) in [(false, "old"), (true, "new")] {
            let fixture = Fixture::new();
            // The journal and files as they are at the moment verification runs.
            let mut journal = Vec::new();
            fixture
                .commit(|| {
                    journal = fs::read(fixture.installation.transaction_file()).unwrap();
                    assert!(backup_path(&fixture.replaced).exists());
                    Ok(())
                })
                .unwrap();
            fs::write(backup_path(&fixture.replaced), b"old").unwrap();
            let mut transaction: Transaction = serde_json::from_slice(&journal).unwrap();
            if finished {
                transaction.phase = Phase::Cleanup;
            }
            transaction.store(&fixture.installation).unwrap();
            let partial = fixture
                .replaced
                .with_file_name(format!("{TEMPORARY_PREFIX}1"));
            fs::write(&partial, b"par").unwrap();

            assert_eq!(recover(&fixture.installation, None).unwrap(), finished);
            fixture.assert_settled(replaced, finished);
            assert!(!partial.exists());
            assert!(!recover(&fixture.installation, None).unwrap());
        }
    }

    #[test]
    fn recovery_keeps_what_the_installer_wrote_meanwhile() {
        let fixture = Fixture::new();
        let mut journal = Vec::new();
        fixture
            .commit(|| {
                journal = fs::read(fixture.installation.transaction_file()).unwrap();
                Ok(())
            })
            .unwrap();
        let transaction: Transaction = serde_json::from_slice(&journal).unwrap();
        transaction.store(&fixture.installation).unwrap();
        fs::write(backup_path(&fixture.replaced), b"old").unwrap();
        for path in [&fixture.replaced, &fixture.created] {
            fs::write(path, b"installer").unwrap();
        }
        assert!(recover(&fixture.installation, None).is_err());

        recover(&fixture.installation, Some(&sha256_bytes(b"installer"))).unwrap();

        fixture.assert_settled("installer", true);
    }

    #[test]
    fn a_foreign_file_at_a_backup_path_stops_the_commit_and_survives() {
        let fixture = Fixture::new();
        let foreign = backup_path(&fixture.replaced);
        fs::write(&foreign, b"old").unwrap();

        assert!(fixture.commit(|| unreachable!()).is_err());

        assert_eq!(fs::read(&foreign).unwrap(), b"old");
        assert!(!fixture.installation.transaction_file().exists());
    }

    #[test]
    fn recovery_refuses_paths_outside_its_roots_and_later_edits() {
        let fixture = Fixture::new();
        let mut journal = Vec::new();
        fixture
            .commit(|| {
                journal = fs::read(fixture.installation.transaction_file()).unwrap();
                Ok(())
            })
            .unwrap();
        let mut transaction: Transaction = serde_json::from_slice(&journal).unwrap();
        fs::write(&fixture.created, b"edited").unwrap();
        fs::write(backup_path(&fixture.replaced), b"old").unwrap();
        transaction.store(&fixture.installation).unwrap();
        assert!(recover(&fixture.installation, None).is_err());
        assert_eq!(fs::read(&fixture.created).unwrap(), b"edited");

        transaction.entries[1].path = fixture.context.home().join(".bashrc");
        transaction.store(&fixture.installation).unwrap();
        assert!(recover(&fixture.installation, None).is_err());
    }

    #[test]
    fn only_a_commit_blocks_the_use_of_the_files() {
        let fixture = Fixture::new();
        assert!(!is_committing(&fixture.installation).unwrap());
        fixture
            .commit(|| {
                assert!(is_committing(&fixture.installation)?);
                Ok(())
            })
            .unwrap();
        let mut transaction = Transaction {
            version: TRANSACTION_VERSION,
            phase: Phase::Commit,
            managed_roots: Vec::new(),
            entries: Vec::new(),
        };
        transaction.store(&fixture.installation).unwrap();
        assert!(is_committing(&fixture.installation).unwrap());
        transaction.phase = Phase::Cleanup;
        transaction.store(&fixture.installation).unwrap();
        assert!(!is_committing(&fixture.installation).unwrap());
        fs::write(fixture.installation.transaction_file(), b"{").unwrap();
        assert!(is_committing(&fixture.installation).is_err());
    }
}
