use crate::safe_fs::{DirectoryHandle, SafeFsError, same_inode, split_path, stat_without_symlinks};
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, Stat, fchmod, fstat, fsync, linkat, openat,
    renameat, renameat_with, statat, unlinkat,
};
use sha2::Digest;
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Prefix of temporary files, which only a crash leaves behind.
pub const TEMPORARY_PREFIX: &str = ".eden-tmp-";
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct AtomicWrite<'a> {
    path: &'a Path,
    contents: &'a [u8],
    mode: u32,
}

impl<'a> AtomicWrite<'a> {
    /// Describe one write. The mode is applied exactly, regardless of the umask.
    pub fn new(path: &'a Path, contents: &'a [u8], mode: u32) -> Self {
        Self {
            path,
            contents,
            mode,
        }
    }

    pub fn path(&self) -> &Path {
        self.path
    }

    pub fn contents(&self) -> &[u8] {
        self.contents
    }
}

/// Create or replace one file. Readers always see either the old or the new contents.
pub fn atomic_write(write: AtomicWrite<'_>) -> Result<(), SafeFsError> {
    commit_with(&[write], Backup::Discard, |_, _| Ok(()))
}

/// Commit several files, rolling every one back when any of them fails.
///
/// Each replaced file remains at the sibling path named by `backup`, and an existing file there
/// stops the commit before anything changes.
pub fn atomic_write_many(
    writes: &[AtomicWrite<'_>],
    backup: fn(&Path) -> PathBuf,
) -> Result<(), SafeFsError> {
    commit_with(writes, Backup::Keep(backup), |_, _| Ok(()))
}

/// The one-generation backup that users see beside a replaced project file.
pub fn backup_path(path: &Path) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".bak");
    PathBuf::from(value)
}

pub fn remove_verified_regular(path: &Path, expected_sha256: &str) -> Result<(), SafeFsError> {
    use std::io::Read;

    let (parent, name) = split_path(path)?;
    let handle = DirectoryHandle::open(parent)?;
    let before = stat_optional(&handle, name, path)?.ok_or_else(|| SafeFsError::Io {
        action: "inspect verified removal source",
        path: path.to_path_buf(),
        source: io::Error::from(io::ErrorKind::NotFound),
    })?;
    if !FileType::from_raw_mode(before.st_mode).is_file() {
        return Err(SafeFsError::UnsafeType {
            path: path.to_path_buf(),
            expected: "an owned regular file",
        });
    }
    let mut file = handle.open_regular_file(name)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|source| SafeFsError::Io {
            action: "hash verified removal source",
            path: path.to_path_buf(),
            source,
        })?;
        if count == 0 {
            break;
        }
        sha2::Digest::update(&mut hasher, &buffer[..count]);
    }
    let actual = format!("{:x}", sha2::Digest::finalize(hasher));
    if actual != expected_sha256 {
        return Err(SafeFsError::ReplacementDetected {
            path: path.to_path_buf(),
        });
    }
    let opened =
        fstat(&file).map_err(|source| io_error("inspect opened removal source", path, source))?;
    if !same_inode(&before, &opened) {
        return Err(SafeFsError::ReplacementDetected {
            path: path.to_path_buf(),
        });
    }
    unlinkat(&handle.descriptor, name, AtFlags::empty())
        .map_err(|source| io_error("remove verified file", path, source))?;
    sync_directory(&handle, parent)
}

pub fn restore_verified_backup(
    path: &Path,
    backup: &Path,
    original_sha256: &str,
    replacement_sha256: Option<&str>,
) -> Result<(), SafeFsError> {
    let (parent, name) = split_path(path)?;
    let (backup_parent, backup_name) = split_path(backup)?;
    if parent != backup_parent {
        return Err(SafeFsError::Conflict {
            path: path.to_path_buf(),
            reason: "backup must be a sibling of its destination",
        });
    }
    let handle = DirectoryHandle::open(parent)?;
    let backup_stat =
        stat_optional(&handle, backup_name, backup)?.ok_or_else(|| SafeFsError::Io {
            action: "inspect verified backup",
            path: backup.to_path_buf(),
            source: io::Error::from(io::ErrorKind::NotFound),
        })?;
    if stat_optional(&handle, name, path)?.is_some() {
        let actual = sha256_regular_at(&handle, name, path)?;
        if actual == original_sha256 {
            let backup_hash = sha256_regular_at(&handle, backup_name, backup)?;
            if backup_hash != original_sha256 {
                return Err(SafeFsError::ReplacementDetected {
                    path: backup.to_path_buf(),
                });
            }
            unlinkat(&handle.descriptor, backup_name, AtFlags::empty())
                .map_err(|source| io_error("remove duplicate backup", backup, source))?;
            return sync_directory(&handle, parent);
        }
        if replacement_sha256 != Some(actual.as_str()) {
            return Err(SafeFsError::ReplacementDetected {
                path: path.to_path_buf(),
            });
        }
    }
    let restored_backup_hash = sha256_regular_at(&handle, backup_name, backup)?;
    if restored_backup_hash != original_sha256 {
        return Err(SafeFsError::ReplacementDetected {
            path: backup.to_path_buf(),
        });
    }
    let backup_current = stat_optional(&handle, backup_name, backup)?.ok_or_else(|| {
        SafeFsError::ReplacementDetected {
            path: backup.to_path_buf(),
        }
    })?;
    if !same_inode(&backup_stat, &backup_current) {
        return Err(SafeFsError::ReplacementDetected {
            path: backup.to_path_buf(),
        });
    }
    renameat(&handle.descriptor, backup_name, &handle.descriptor, name)
        .map_err(|source| io_error("restore verified backup", path, source))?;
    sync_directory(&handle, parent)
}

#[derive(Clone, Copy)]
enum Backup {
    Keep(fn(&Path) -> PathBuf),
    Discard,
}

struct StagedWrite {
    parent: PathBuf,
    destination_name: PathBuf,
    destination: PathBuf,
    backup_name: PathBuf,
    temporary_name: PathBuf,
    handle: DirectoryHandle,
    original: Option<(Stat, String)>,
    temporary: Stat,
    backed_up: bool,
    installed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitStep {
    BeforeBackup,
    BeforeInstall,
    AfterInstall,
}

fn commit_with(
    writes: &[AtomicWrite<'_>],
    backup: Backup,
    mut hook: impl FnMut(CommitStep, usize) -> Result<(), SafeFsError>,
) -> Result<(), SafeFsError> {
    let mut destinations = HashSet::new();
    for write in writes {
        if !destinations.insert(write.path) {
            return Err(SafeFsError::Conflict {
                path: write.path.to_path_buf(),
                reason: "duplicate destination in one atomic commit",
            });
        }
    }

    let mut staged = Vec::with_capacity(writes.len());
    let result = (|| {
        for write in writes {
            staged.push(stage_write(write, backup)?);
        }
        for (index, entry) in staged.iter_mut().enumerate() {
            install_staged(entry, backup, |step| hook(step, index))?;
        }
        sync_all_directories(&staged)
    })();
    if let Err(original) = result {
        if let Err(rollback) = rollback(&mut staged) {
            return Err(SafeFsError::RollbackFailed {
                original: Box::new(original),
                rollback: Box::new(rollback),
            });
        }
        return Err(original);
    }
    Ok(())
}

fn install_staged(
    entry: &mut StagedWrite,
    backup: Backup,
    mut hook: impl FnMut(CommitStep) -> Result<(), SafeFsError>,
) -> Result<(), SafeFsError> {
    hook(CommitStep::BeforeBackup)?;
    if entry.original.is_some() && matches!(backup, Backup::Keep(_)) {
        // The destination stays in place, so readers never observe it missing.
        linkat(
            &entry.handle.descriptor,
            &entry.destination_name,
            &entry.handle.descriptor,
            &entry.backup_name,
            AtFlags::empty(),
        )
        .map_err(|source| io_error("create backup for", &entry.destination, source))?;
        entry.backed_up = true;
    }
    hook(CommitStep::BeforeInstall)?;
    if let Some((original, original_sha256)) = &entry.original {
        verify_file_at(
            &entry.handle,
            &entry.destination_name,
            &entry.destination,
            original,
            original_sha256,
        )?;
        renameat(
            &entry.handle.descriptor,
            &entry.temporary_name,
            &entry.handle.descriptor,
            &entry.destination_name,
        )
        .map_err(|source| io_error("replace", &entry.destination, source))?;
    } else {
        rename_noreplace(
            &entry.handle,
            &entry.temporary_name,
            &entry.handle,
            &entry.destination_name,
            "install",
            &entry.destination,
        )?;
    }
    entry.installed = true;
    hook(CommitStep::AfterInstall)
}

fn stage_write(write: &AtomicWrite<'_>, backup: Backup) -> Result<StagedWrite, SafeFsError> {
    let (parent, name) = split_path(write.path)?;
    let handle = DirectoryHandle::open(parent)?;
    validate_mode(write.mode, write.path)?;
    let original = inspect_existing_destination(write.path, &handle, name)?
        .map(|stat| Ok::<_, SafeFsError>((stat, sha256_regular_at(&handle, name, write.path)?)))
        .transpose()?;
    let backup_name = match backup {
        Backup::Keep(backup) => backup(name),
        Backup::Discard => backup_path(name),
    };
    if matches!(backup, Backup::Keep(_)) {
        let path = parent.join(&backup_name);
        if stat_optional(&handle, &backup_name, &path)?.is_some() {
            return Err(SafeFsError::Conflict {
                path,
                reason: "one-generation backup already exists",
            });
        }
    }
    let (temporary_name, temporary) =
        create_temporary_file(&handle, parent, write.contents, write.mode)?;
    Ok(StagedWrite {
        parent: parent.to_path_buf(),
        destination_name: name.to_path_buf(),
        destination: write.path.to_path_buf(),
        backup_name,
        temporary_name,
        handle,
        original,
        temporary,
        backed_up: false,
        installed: false,
    })
}

fn verify_file_at(
    handle: &DirectoryHandle,
    name: &Path,
    path: &Path,
    expected_stat: &Stat,
    expected_sha256: &str,
) -> Result<(), SafeFsError> {
    let actual_stat =
        stat_optional(handle, name, path)?.ok_or_else(|| SafeFsError::ReplacementDetected {
            path: path.to_path_buf(),
        })?;
    if !same_inode(expected_stat, &actual_stat)
        || sha256_regular_at(handle, name, path)? != expected_sha256
    {
        return Err(SafeFsError::ReplacementDetected {
            path: path.to_path_buf(),
        });
    }
    let after_hash_stat =
        stat_optional(handle, name, path)?.ok_or_else(|| SafeFsError::ReplacementDetected {
            path: path.to_path_buf(),
        })?;
    if !same_inode(&actual_stat, &after_hash_stat) {
        return Err(SafeFsError::ReplacementDetected {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

/// Durably write a uniquely named sibling that a caller renames or links into place.
pub(crate) fn create_temporary_file(
    handle: &DirectoryHandle,
    parent: &Path,
    contents: &[u8],
    mode: u32,
) -> Result<(PathBuf, Stat), SafeFsError> {
    for _ in 0..100 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // The process ID alone is not unique among hosts that share the directory.
        let name = PathBuf::from(format!(
            "{TEMPORARY_PREFIX}{}-{stamp}-{sequence}",
            std::process::id()
        ));
        let display_path = parent.join(&name);
        let descriptor = match openat(
            &handle.descriptor,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(descriptor) => descriptor,
            Err(rustix::io::Errno::EXIST) => continue,
            Err(source) => return Err(io_error("create temporary file", &display_path, source)),
        };
        let mut file = File::from(descriptor);
        let written = file
            .write_all(contents)
            .and_then(|()| Ok(fchmod(&file, Mode::from_raw_mode(mode))?))
            .and_then(|()| file.sync_all())
            .and_then(|()| Ok(fstat(&file)?));
        return match written {
            Ok(stat) => Ok((name, stat)),
            Err(source) => {
                let _ = unlinkat(&handle.descriptor, &name, AtFlags::empty());
                Err(SafeFsError::Io {
                    action: "write and sync temporary file",
                    path: display_path,
                    source,
                })
            }
        };
    }
    Err(SafeFsError::Conflict {
        path: parent.to_path_buf(),
        reason: "could not allocate a unique temporary file",
    })
}

fn rollback(staged: &mut [StagedWrite]) -> Result<(), SafeFsError> {
    for entry in staged.iter_mut().rev() {
        if entry.installed {
            let actual = stat_optional(&entry.handle, &entry.destination_name, &entry.destination)?;
            if !actual.is_some_and(|stat| same_inode(&stat, &entry.temporary)) {
                return Err(SafeFsError::ReplacementDetected {
                    path: entry.destination.clone(),
                });
            }
            if entry.backed_up {
                renameat(
                    &entry.handle.descriptor,
                    &entry.backup_name,
                    &entry.handle.descriptor,
                    &entry.destination_name,
                )
                .map_err(|source| io_error("restore backup for", &entry.destination, source))?;
                entry.backed_up = false;
            } else if entry.original.is_none() {
                unlinkat(
                    &entry.handle.descriptor,
                    &entry.destination_name,
                    AtFlags::empty(),
                )
                .map_err(|source| {
                    io_error("remove newly installed file", &entry.destination, source)
                })?;
            }
            entry.installed = false;
        } else {
            unlink_if_present(&entry.handle, &entry.temporary_name, &entry.parent)?;
        }
        if entry.backed_up {
            unlink_if_present(&entry.handle, &entry.backup_name, &entry.parent)?;
            entry.backed_up = false;
        }
    }
    sync_all_directories(staged)
}

fn unlink_if_present(
    handle: &DirectoryHandle,
    name: &Path,
    parent: &Path,
) -> Result<(), SafeFsError> {
    match unlinkat(&handle.descriptor, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(source) => Err(io_error("remove staged file", &parent.join(name), source)),
    }
}

fn sync_all_directories(staged: &[StagedWrite]) -> Result<(), SafeFsError> {
    let mut synced = HashSet::new();
    for entry in staged {
        if synced.insert(&entry.parent) {
            sync_directory(&entry.handle, &entry.parent)?;
        }
    }
    Ok(())
}

fn sync_directory(handle: &DirectoryHandle, path: &Path) -> Result<(), SafeFsError> {
    fsync(&handle.descriptor).map_err(|source| io_error("sync directory", path, source))
}

fn inspect_existing_destination(
    destination: &Path,
    handle: &DirectoryHandle,
    name: &Path,
) -> Result<Option<Stat>, SafeFsError> {
    let stat = stat_optional(handle, name, destination)?;
    if let Some(metadata) = stat.as_ref() {
        if !FileType::from_raw_mode(metadata.st_mode).is_file() {
            return Err(SafeFsError::UnsafeType {
                path: destination.to_path_buf(),
                expected: "an owned regular file",
            });
        }
        let current = stat_without_symlinks(destination)?;
        if !same_inode(metadata, &current) {
            return Err(SafeFsError::ReplacementDetected {
                path: destination.to_path_buf(),
            });
        }
        let uid = rustix::process::geteuid().as_raw();
        if metadata.st_uid != uid {
            return Err(SafeFsError::WrongOwner {
                path: destination.to_path_buf(),
                expected: uid,
                actual: metadata.st_uid,
            });
        }
    }
    Ok(stat)
}

fn stat_optional(
    handle: &DirectoryHandle,
    name: &Path,
    display_path: &Path,
) -> Result<Option<Stat>, SafeFsError> {
    match statat(&handle.descriptor, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(source) if source == rustix::io::Errno::NOENT => Ok(None),
        Err(source) => Err(io_error("inspect path", display_path, source)),
    }
}

fn validate_mode(mode: u32, path: &Path) -> Result<(), SafeFsError> {
    if mode & !0o777 != 0 {
        return Err(SafeFsError::Conflict {
            path: path.to_path_buf(),
            reason: "special permission bits are not allowed",
        });
    }
    Ok(())
}

fn sha256_regular_at(
    handle: &DirectoryHandle,
    name: &Path,
    display_path: &Path,
) -> Result<String, SafeFsError> {
    use sha2::Digest;
    use std::io::Read;

    let mut file = handle.open_regular_file(name)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|source| SafeFsError::Io {
            action: "hash sibling file",
            path: display_path.to_path_buf(),
            source,
        })?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn rename_noreplace(
    old_dir: &DirectoryHandle,
    old_name: &Path,
    new_dir: &DirectoryHandle,
    new_name: &Path,
    action: &'static str,
    display_path: &Path,
) -> Result<(), SafeFsError> {
    match renameat_with(
        &old_dir.descriptor,
        old_name,
        &new_dir.descriptor,
        new_name,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Ok(()),
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {
            rename_noreplace_via_link(old_dir, old_name, new_dir, new_name, action, display_path)
        }
        Err(source) => Err(io_error(action, display_path, source)),
    }
}

fn rename_noreplace_via_link(
    old_dir: &DirectoryHandle,
    old_name: &Path,
    new_dir: &DirectoryHandle,
    new_name: &Path,
    action: &'static str,
    display_path: &Path,
) -> Result<(), SafeFsError> {
    let before = statat(&old_dir.descriptor, old_name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|source| io_error(action, display_path, source))?;
    linkat(
        &old_dir.descriptor,
        old_name,
        &new_dir.descriptor,
        new_name,
        AtFlags::empty(),
    )
    .map_err(|source| io_error(action, display_path, source))?;
    let after = statat(&new_dir.descriptor, new_name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|source| io_error(action, display_path, source))?;
    if !same_inode(&before, &after) {
        return Err(SafeFsError::ReplacementDetected {
            path: display_path.to_path_buf(),
        });
    }
    unlinkat(&old_dir.descriptor, old_name, AtFlags::empty())
        .map_err(|source| io_error(action, display_path, source))?;
    Ok(())
}

fn io_error(action: &'static str, path: &Path, source: rustix::io::Errno) -> SafeFsError {
    SafeFsError::Io {
        action,
        path: path.to_path_buf(),
        source: io::Error::from_raw_os_error(source.raw_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn atomically_creates_a_file() {
        let context = TestContext::new();
        let path = context.root().join("state");

        atomic_write(AtomicWrite::new(&path, b"state-v1", 0o600)).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"state-v1");
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn single_writes_replace_repeatedly_without_leaving_a_backup() {
        let context = TestContext::new();
        let path = context.home().join("state");

        for contents in ["v1", "v2", "v3"] {
            atomic_write(AtomicWrite::new(&path, contents.as_bytes(), 0o640)).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }

        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(std::fs::read_dir(context.home()).unwrap().count(), 1);
    }

    #[test]
    fn multi_file_commits_keep_a_one_generation_backup() {
        let context = TestContext::new();
        let path = context.write_fixture("state", "state-v1");

        atomic_write_many(&[AtomicWrite::new(&path, b"state-v2", 0o600)], backup_path).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"state-v2");
        assert_eq!(std::fs::read(backup_path(&path)).unwrap(), b"state-v1");
    }

    #[test]
    fn readers_never_observe_a_missing_destination() {
        let context = TestContext::new();
        let path = context.write_fixture("state", "initial");
        let done = AtomicBool::new(false);

        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    assert!(!std::fs::read(&path).unwrap().is_empty());
                }
            });
            for index in 0..100 {
                let contents = format!("version {index}");
                let write = AtomicWrite::new(&path, contents.as_bytes(), 0o600);
                if index % 2 == 0 {
                    atomic_write(write).unwrap();
                } else {
                    atomic_write_many(&[write], backup_path).unwrap();
                    std::fs::remove_file(backup_path(&path)).unwrap();
                }
            }
            done.store(true, Ordering::Relaxed);
            reader.join().unwrap();
        });
    }

    #[test]
    fn backup_collision_stops_before_changing_original() {
        let context = TestContext::new();
        let path = context.write_fixture("state", "state-v1");
        context.write_fixture("state.bak", "existing backup");

        assert!(
            atomic_write_many(&[AtomicWrite::new(&path, b"state-v2", 0o600)], backup_path).is_err()
        );

        assert_eq!(std::fs::read(path).unwrap(), b"state-v1");
    }

    #[test]
    fn detects_destination_content_change_after_staging() {
        let context = TestContext::new();
        let path = context.write_fixture("state", "state-v1");

        for backup in [Backup::Keep(backup_path), Backup::Discard] {
            std::fs::write(&path, b"state-v1").unwrap();
            let writes = [AtomicWrite::new(&path, b"state-v2", 0o600)];
            let result = commit_with(&writes, backup, |step, _| {
                if step == CommitStep::BeforeInstall {
                    std::fs::write(&path, b"external update").unwrap();
                }
                Ok(())
            });

            assert!(result.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"external update");
            assert!(!backup_path(&path).exists());
        }
    }

    #[test]
    fn rejects_special_permission_bits_before_writing() {
        let context = TestContext::new();
        let path = context.root().join("state");

        assert!(atomic_write(AtomicWrite::new(&path, b"state-v1", 0o4600)).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn validates_entire_batch_before_commit() {
        let context = TestContext::new();
        let first = context.write_fixture("first", "first-v1");
        let second = context.write_fixture("second", "second-v1");
        let unsafe_path = context.root().join("unsafe");
        std::os::unix::fs::symlink(&second, &unsafe_path).unwrap();
        let writes = [
            AtomicWrite::new(&first, b"first-v2", 0o600),
            AtomicWrite::new(&unsafe_path, b"unsafe", 0o600),
        ];

        assert!(atomic_write_many(&writes, backup_path).is_err());

        assert_eq!(std::fs::read(first).unwrap(), b"first-v1");
        assert_eq!(std::fs::read(second).unwrap(), b"second-v1");
    }

    #[test]
    fn injected_mid_commit_failure_rolls_back_all_files() {
        let context = TestContext::new();
        let first = context.write_fixture("first", "first-v1");
        let second = context.write_fixture("second", "second-v1");
        let failed = AtomicBool::new(false);
        let writes = [
            AtomicWrite::new(&first, b"first-v2", 0o600),
            AtomicWrite::new(&second, b"second-v2", 0o600),
        ];

        let result = commit_with(&writes, Backup::Keep(backup_path), |step, index| {
            if step == CommitStep::AfterInstall
                && index == 0
                && !failed.swap(true, Ordering::Relaxed)
            {
                return Err(SafeFsError::Io {
                    action: "inject commit failure",
                    path: second.clone(),
                    source: io::Error::other("injected"),
                });
            }
            Ok(())
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(first).unwrap(), b"first-v1");
        assert_eq!(std::fs::read(second).unwrap(), b"second-v1");
        assert!(!context.root().join("first.bak").exists());
        assert!(!context.root().join("second.bak").exists());
    }

    #[test]
    fn linkat_noreplace_fallback_moves_regular_file_without_overwriting() {
        let context = TestContext::new();
        let handle = DirectoryHandle::open(context.root()).unwrap();
        let source = context.write_fixture("src", "payload");
        let existing = context.write_fixture("existing", "keep");

        assert!(
            rename_noreplace_via_link(
                &handle,
                Path::new("src"),
                &handle,
                Path::new("existing"),
                "install",
                &existing,
            )
            .is_err()
        );
        assert!(source.exists());
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");

        let dest = context.root().join("dest");
        rename_noreplace_via_link(
            &handle,
            Path::new("src"),
            &handle,
            Path::new("dest"),
            "install",
            &dest,
        )
        .unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"payload");
    }
}
