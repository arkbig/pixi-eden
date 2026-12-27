use crate::safe_fs::{
    DirectoryHandle, SafeFsError, same_inode, stat_without_symlinks, validate_owned_directory,
    validate_single_component,
};
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, Stat, fstat, fsync, linkat, openat,
    renameat_with, statat, unlinkat,
};
use sha2::Digest;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct AtomicWrite<'a> {
    path: &'a Path,
    contents: &'a [u8],
    mode: u32,
}

impl<'a> AtomicWrite<'a> {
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
}

pub fn atomic_write(write: AtomicWrite<'_>) -> Result<(), SafeFsError> {
    atomic_write_many(std::slice::from_ref(&write))
}

pub fn atomic_write_many(writes: &[AtomicWrite<'_>]) -> Result<(), SafeFsError> {
    commit_with(writes, |_, _| Ok(()))
}

pub fn quarantine(path: &Path, quarantine_path: &Path) -> Result<(), SafeFsError> {
    let (source_parent, source_name) = split_path(path)?;
    let (destination_parent, destination_name) = split_path(quarantine_path)?;
    let source_handle = DirectoryHandle::open(source_parent)?;
    let destination_handle = DirectoryHandle::open(destination_parent)?;
    let source_stat = inspect_owned_regular(path, &source_handle, source_name)?;

    if stat_optional(&destination_handle, destination_name, quarantine_path)?.is_some() {
        return Err(SafeFsError::Conflict {
            path: quarantine_path.to_path_buf(),
            reason: "quarantine destination already exists",
        });
    }
    rename_noreplace(
        &source_handle,
        source_name,
        &destination_handle,
        destination_name,
        "quarantine",
        path,
    )?;

    let moved = stat_optional(&destination_handle, destination_name, quarantine_path)?.ok_or_else(
        || SafeFsError::ReplacementDetected {
            path: quarantine_path.to_path_buf(),
        },
    )?;
    if !same_inode(&source_stat, &moved) {
        return Err(SafeFsError::ReplacementDetected {
            path: quarantine_path.to_path_buf(),
        });
    }
    sync_directory(&source_handle, source_parent)?;
    if source_handle.canonical_path() != destination_handle.canonical_path() {
        sync_directory(&destination_handle, destination_parent)?;
    }
    Ok(())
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
        if replacement_sha256.is_some_and(|expected| expected == actual) {
            unlinkat(&handle.descriptor, name, AtFlags::empty())
                .map_err(|source| io_error("remove replacement before restore", path, source))?;
        } else {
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
    rename_noreplace(
        &handle,
        backup_name,
        &handle,
        name,
        "restore verified backup",
        path,
    )?;
    sync_directory(&handle, parent)
}

struct StagedWrite {
    parent: PathBuf,
    destination_name: PathBuf,
    destination: PathBuf,
    backup_name: PathBuf,
    temporary_name: PathBuf,
    handle: DirectoryHandle,
    original: Option<Stat>,
    original_sha256: Option<String>,
    temporary: Option<Stat>,
    replacement_sha256: String,
    backed_up: bool,
    installed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitStep {
    BeforeBackup,
    AfterBackup,
    AfterInstall,
}

fn commit_with(
    writes: &[AtomicWrite<'_>],
    mut hook: impl FnMut(CommitStep, usize) -> Result<(), SafeFsError>,
) -> Result<(), SafeFsError> {
    if writes.is_empty() {
        return Ok(());
    }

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
    for write in writes {
        match stage_write(write.clone()) {
            Ok(entry) => staged.push(entry),
            Err(error) => {
                if let Err(cleanup) = cleanup_staged(&staged) {
                    return Err(SafeFsError::RollbackFailed {
                        original: Box::new(error),
                        rollback: Box::new(cleanup),
                    });
                }
                return Err(error);
            }
        }
    }

    let mut committed = 0;
    let result = (|| -> Result<(), SafeFsError> {
        for (index, entry) in staged.iter_mut().enumerate() {
            if entry.original.is_some() {
                hook(CommitStep::BeforeBackup, index)?;
                verify_file_at(
                    &entry.handle,
                    &entry.destination_name,
                    &entry.destination,
                    entry.original.as_ref().expect("original stat exists"),
                    entry
                        .original_sha256
                        .as_deref()
                        .expect("original hash exists"),
                )?;
                rename_noreplace(
                    &entry.handle,
                    &entry.destination_name,
                    &entry.handle,
                    &entry.backup_name,
                    "create backup for",
                    &entry.destination,
                )?;
                entry.backed_up = true;
                verify_file_at(
                    &entry.handle,
                    &entry.backup_name,
                    &entry.parent.join(&entry.backup_name),
                    entry.original.as_ref().expect("original stat exists"),
                    entry
                        .original_sha256
                        .as_deref()
                        .expect("original hash exists"),
                )?;
                hook(CommitStep::AfterBackup, index)?;
                verify_file_at(
                    &entry.handle,
                    &entry.backup_name,
                    &entry.parent.join(&entry.backup_name),
                    entry.original.as_ref().expect("original stat exists"),
                    entry
                        .original_sha256
                        .as_deref()
                        .expect("original hash exists"),
                )?;
            } else {
                hook(CommitStep::BeforeBackup, index)?;
                if stat_optional(&entry.handle, &entry.destination_name, &entry.destination)?
                    .is_some()
                {
                    return Err(SafeFsError::ReplacementDetected {
                        path: entry.destination.clone(),
                    });
                }
            }

            rename_noreplace(
                &entry.handle,
                &entry.temporary_name,
                &entry.handle,
                &entry.destination_name,
                "install",
                &entry.destination,
            )?;
            entry.installed = true;
            verify_file_at(
                &entry.handle,
                &entry.destination_name,
                &entry.destination,
                entry.temporary.as_ref().expect("temporary stat exists"),
                &entry.replacement_sha256,
            )?;
            hook(CommitStep::AfterInstall, index)?;
            committed = index + 1;
        }
        sync_all_directories(&staged)?;
        Ok(())
    })();

    if let Err(original) = result {
        if let Err(rollback) = rollback(&mut staged, committed) {
            return Err(SafeFsError::RollbackFailed {
                original: Box::new(original),
                rollback: Box::new(rollback),
            });
        }
        return Err(original);
    }
    Ok(())
}

fn stage_write(write: AtomicWrite<'_>) -> Result<StagedWrite, SafeFsError> {
    let (parent, name) = split_path(write.path)?;
    let handle = DirectoryHandle::open(parent)?;
    validate_mode(write.mode, write.path)?;
    let original = inspect_existing_destination(write.path, &handle, name)?;
    let original_sha256 = original
        .as_ref()
        .map(|_| sha256_regular_at(&handle, name, write.path))
        .transpose()?;
    let replacement_sha256 = format!("{:x}", sha2::Sha256::digest(write.contents));
    let backup_name = append_suffix(name, ".bak");
    if stat_optional(&handle, &backup_name, &parent.join(&backup_name))?.is_some() {
        return Err(SafeFsError::Conflict {
            path: parent.join(&backup_name),
            reason: "one-generation backup already exists",
        });
    }

    let (temporary_name, temporary_stat) =
        create_temporary_file(&handle, parent, write.contents, write.mode)?;
    let destination = write.path.to_path_buf();
    Ok(StagedWrite {
        parent: parent.to_path_buf(),
        destination_name: name.to_path_buf(),
        destination,
        backup_name,
        temporary_name,
        handle,
        original,
        original_sha256,
        temporary: Some(temporary_stat),
        replacement_sha256,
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

fn create_temporary_file(
    handle: &DirectoryHandle,
    parent: &Path,
    contents: &[u8],
    mode: u32,
) -> Result<(PathBuf, Stat), SafeFsError> {
    for _ in 0..100 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let name = PathBuf::from(format!(".pixied-tmp-{}-{sequence}", std::process::id()));
        validate_single_component(&name)?;
        let display_path = parent.join(&name);
        match openat(
            &handle.descriptor,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_raw_mode(mode),
        ) {
            Ok(descriptor) => {
                let stat = fstat(&descriptor)
                    .map_err(|source| io_error("inspect temporary file", &display_path, source))?;
                let mut file = File::from(descriptor);
                file.write_all(contents)
                    .and_then(|()| file.sync_all())
                    .map_err(|source| SafeFsError::Io {
                        action: "write and sync temporary file",
                        path: display_path,
                        source,
                    })?;
                drop(file);
                return Ok((name, stat));
            }
            Err(source) if source == rustix::io::Errno::EXIST => continue,
            Err(source) => return Err(io_error("create temporary file", &display_path, source)),
        }
    }
    Err(SafeFsError::Conflict {
        path: parent.to_path_buf(),
        reason: "could not allocate a unique temporary file",
    })
}

fn rollback(staged: &mut [StagedWrite], committed: usize) -> Result<(), SafeFsError> {
    for index in (0..staged.len()).rev() {
        let entry = &mut staged[index];
        if entry.installed {
            let actual = stat_optional(&entry.handle, &entry.destination_name, &entry.destination)?;
            let temporary = entry
                .temporary
                .as_ref()
                .expect("installed file has temporary metadata");
            if !actual
                .as_ref()
                .is_some_and(|stat| same_inode(stat, temporary))
            {
                return Err(SafeFsError::ReplacementDetected {
                    path: entry.destination.clone(),
                });
            }
            unlinkat(
                &entry.handle.descriptor,
                &entry.destination_name,
                AtFlags::empty(),
            )
            .map_err(|source| {
                io_error("remove newly installed file", &entry.destination, source)
            })?;
            entry.installed = false;
        }
        if entry.backed_up {
            rename_noreplace(
                &entry.handle,
                &entry.backup_name,
                &entry.handle,
                &entry.destination_name,
                "restore backup for",
                &entry.destination,
            )?;
            entry.backed_up = false;
        }
        if !entry.installed
            && index >= committed
            && stat_optional(
                &entry.handle,
                &entry.temporary_name,
                &entry.parent.join(&entry.temporary_name),
            )?
            .is_some()
        {
            unlinkat(
                &entry.handle.descriptor,
                &entry.temporary_name,
                AtFlags::empty(),
            )
            .map_err(|source| {
                io_error(
                    "remove staged temporary file",
                    &entry.parent.join(&entry.temporary_name),
                    source,
                )
            })?;
        }
    }
    sync_all_directories(staged)
}

fn cleanup_staged(staged: &[StagedWrite]) -> Result<(), SafeFsError> {
    for entry in staged {
        if stat_optional(
            &entry.handle,
            &entry.temporary_name,
            &entry.parent.join(&entry.temporary_name),
        )?
        .is_some()
        {
            unlinkat(
                &entry.handle.descriptor,
                &entry.temporary_name,
                AtFlags::empty(),
            )
            .map_err(|source| {
                io_error(
                    "remove staged temporary file",
                    &entry.parent.join(&entry.temporary_name),
                    source,
                )
            })?;
            sync_directory(&entry.handle, &entry.parent)?;
        }
    }
    Ok(())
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

fn inspect_owned_regular(
    display_path: &Path,
    handle: &DirectoryHandle,
    name: &Path,
) -> Result<Stat, SafeFsError> {
    inspect_existing_destination(display_path, handle, name)?.ok_or_else(|| SafeFsError::Io {
        action: "inspect quarantine source",
        path: display_path.to_path_buf(),
        source: io::Error::from(io::ErrorKind::NotFound),
    })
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

fn split_path(path: &Path) -> Result<(&Path, &Path), SafeFsError> {
    crate::safe_fs::validate_absolute_path(path)?;
    let parent = path.parent().ok_or_else(|| SafeFsError::InvalidPath {
        path: path.to_path_buf(),
        reason: "path has no parent",
    })?;
    let name = path
        .file_name()
        .map(Path::new)
        .ok_or_else(|| SafeFsError::InvalidPath {
            path: path.to_path_buf(),
            reason: "path has no file name",
        })?;
    validate_single_component(name)?;
    validate_owned_directory(parent)?;
    Ok((parent, name))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(OsStr::new(suffix));
    PathBuf::from(value)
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
    fn preserves_one_generation_backup() {
        let context = TestContext::new();
        let path = context.write_fixture("state", "state-v1");
        let backup = context.root().join("state.bak");

        atomic_write(AtomicWrite::new(&path, b"state-v2", 0o600)).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"state-v2");
        assert_eq!(std::fs::read(backup).unwrap(), b"state-v1");
    }

    #[test]
    fn backup_collision_stops_before_changing_original() {
        let context = TestContext::new();
        let path = context.write_fixture("state", "state-v1");
        context.write_fixture("state.bak", "existing backup");

        assert!(atomic_write(AtomicWrite::new(&path, b"state-v2", 0o600)).is_err());

        assert_eq!(std::fs::read(path).unwrap(), b"state-v1");
    }

    #[test]
    fn detects_destination_content_change_after_staging() {
        let context = TestContext::new();
        let path = context.write_fixture("state", "state-v1");

        let result = commit_with(&[AtomicWrite::new(&path, b"state-v2", 0o600)], |step, _| {
            if step == CommitStep::BeforeBackup {
                std::fs::write(&path, b"external update").unwrap();
            }
            Ok(())
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"external update");
        assert!(!context.root().join("state.bak").exists());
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

        assert!(atomic_write_many(&writes).is_err());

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

        let result = commit_with(&writes, |step, index| {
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
    fn quarantine_preserves_the_source_inode() {
        let context = TestContext::new();
        let source = context.write_fixture("state", "state-v1");
        let quarantine_dir = context.root().join("quarantine");
        std::fs::create_dir(&quarantine_dir).unwrap();
        let destination = quarantine_dir.join("state");

        quarantine(&source, &destination).unwrap();

        assert!(!source.exists());
        assert_eq!(std::fs::read(destination).unwrap(), b"state-v1");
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
