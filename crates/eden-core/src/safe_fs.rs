use crate::{AppError, ErrorKind};
use rustix::fd::OwnedFd;
use rustix::fs::{
    AtFlags, FileType, Mode, NFS_SUPER_MAGIC, OFlags, Stat, StatVfsMountFlags, fstat, open, openat,
    statat, statfs, statvfs,
};
use rustix::process::geteuid;
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesystemKind {
    Local,
    Nfs,
    Unsupported(u64),
}

#[derive(Debug)]
pub enum SafeFsError {
    InvalidPath {
        path: PathBuf,
        reason: &'static str,
    },
    NonCanonical {
        path: PathBuf,
        canonical: PathBuf,
    },
    UnsafeType {
        path: PathBuf,
        expected: &'static str,
    },
    WrongOwner {
        path: PathBuf,
        expected: u32,
        actual: u32,
    },
    UnsafePermissions {
        path: PathBuf,
        required: &'static str,
    },
    WrongFilesystem {
        path: PathBuf,
        found: FilesystemKind,
    },
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    ReplacementDetected {
        path: PathBuf,
    },
    Conflict {
        path: PathBuf,
        reason: &'static str,
    },
    RollbackFailed {
        original: Box<SafeFsError>,
        rollback: Box<SafeFsError>,
    },
}

impl fmt::Display for SafeFsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { path, reason } => {
                write!(formatter, "invalid path {}: {reason}", path.display())
            }
            Self::NonCanonical { path, canonical } => write!(
                formatter,
                "path is not canonical: {} (canonical form is {})",
                path.display(),
                canonical.display()
            ),
            Self::UnsafeType { path, expected } => write!(
                formatter,
                "unsafe file type for {}: expected {expected}",
                path.display()
            ),
            Self::WrongOwner {
                path,
                expected,
                actual,
            } => write!(
                formatter,
                "wrong owner for {}: expected uid {expected}, found uid {actual}",
                path.display()
            ),
            Self::UnsafePermissions { path, required } => write!(
                formatter,
                "unsafe permissions for {}: {required} required",
                path.display()
            ),
            Self::WrongFilesystem { path, found } => write!(
                formatter,
                "path is not on a supported local filesystem: {} ({found:?})",
                path.display()
            ),
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "could not {action} {}: {source}", path.display()),
            Self::ReplacementDetected { path } => {
                write!(formatter, "path changed during open: {}", path.display())
            }
            Self::Conflict { path, reason } => {
                write!(formatter, "conflict at {}: {reason}", path.display())
            }
            Self::RollbackFailed { original, rollback } => write!(
                formatter,
                "atomic commit failed ({original}); rollback also failed: {rollback}"
            ),
        }
    }
}

impl std::error::Error for SafeFsError {}

impl From<SafeFsError> for AppError {
    fn from(error: SafeFsError) -> Self {
        let kind = match error {
            SafeFsError::Io { .. } => ErrorKind::System,
            _ => ErrorKind::User,
        };
        Self::new(kind, error.to_string())
    }
}

pub fn validate_absolute_path(path: &Path) -> Result<(), SafeFsError> {
    if path.as_os_str().is_empty() {
        return Err(invalid_path(path, "path is empty"));
    }
    if !path.is_absolute() {
        return Err(invalid_path(path, "path must be absolute"));
    }
    Ok(())
}

pub(crate) fn canonicalize(path: &Path) -> Result<PathBuf, SafeFsError> {
    validate_absolute_path(path)?;
    path.canonicalize().map_err(|source| SafeFsError::Io {
        action: "canonicalize",
        path: path.to_path_buf(),
        source,
    })
}

pub fn validate_canonical_path(path: &Path) -> Result<PathBuf, SafeFsError> {
    let canonical = canonicalize(path)?;
    if canonical != path {
        return Err(SafeFsError::NonCanonical {
            path: path.to_path_buf(),
            canonical,
        });
    }
    Ok(canonical)
}

pub fn current_uid() -> u32 {
    geteuid().as_raw()
}

pub fn validate_owned_directory(path: &Path) -> Result<PathBuf, SafeFsError> {
    let canonical = validate_canonical_path(path)?;
    let metadata = std::fs::symlink_metadata(path).map_err(|source| SafeFsError::Io {
        action: "inspect",
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(SafeFsError::UnsafeType {
            path: path.to_path_buf(),
            expected: "an owned directory",
        });
    }
    let stat = stat_without_symlinks(path)?;
    validate_owner(path, &stat)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if metadata.permissions().mode() & 0o300 != 0o300 {
            return Err(SafeFsError::UnsafePermissions {
                path: path.to_path_buf(),
                required: "owner write and search permissions",
            });
        }
    }
    Ok(canonical)
}

pub fn validate_owned_regular_file(path: &Path) -> Result<PathBuf, SafeFsError> {
    let canonical = validate_canonical_path(path)?;
    let stat = stat_without_symlinks(path)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(SafeFsError::UnsafeType {
            path: path.to_path_buf(),
            expected: "an owned regular file",
        });
    }
    validate_owner(path, &stat)?;
    Ok(canonical)
}

/// Report whether anything, including a dangling symlink, occupies the path.
pub fn path_is_occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Like `path_is_occupied`, but report a path that cannot be inspected instead of calling it free.
///
/// Use this wherever a missing file permits a removal or ends a recovery. A network filesystem can
/// fail to inspect a file that is still there.
pub fn try_path_is_occupied(path: &Path) -> Result<bool, SafeFsError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(source)
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(source) => Err(SafeFsError::Io {
            action: "inspect",
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Read an owned regular file without following symlinks.
pub fn read_owned_file(path: &Path) -> Result<Vec<u8>, SafeFsError> {
    use std::io::Read;

    let (parent, name) = split_path(path)?;
    let mut contents = Vec::new();
    DirectoryHandle::open(parent)?
        .open_regular_file(name)?
        .read_to_end(&mut contents)
        .map_err(|source| SafeFsError::Io {
            action: "read",
            path: path.to_path_buf(),
            source,
        })?;
    Ok(contents)
}

/// Split an absolute path into its parent directory and its final component.
pub(crate) fn split_path(path: &Path) -> Result<(&Path, &Path), SafeFsError> {
    validate_absolute_path(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid_path(path, "path has no parent"))?;
    let name = path
        .file_name()
        .map(Path::new)
        .ok_or_else(|| invalid_path(path, "path has no file name"))?;
    validate_single_component(name)?;
    Ok((parent, name))
}

pub fn filesystem_kind(path: &Path) -> Result<FilesystemKind, SafeFsError> {
    validate_absolute_path(path)?;
    let stat = statfs(path).map_err(|source| SafeFsError::Io {
        action: "inspect filesystem for",
        path: path.to_path_buf(),
        source: io::Error::from_raw_os_error(source.raw_os_error()),
    })?;
    Ok(classify_filesystem_magic(stat.f_type as u64))
}

/// Whether the filesystem of an existing path is mounted so that no program on it can start.
pub fn forbids_execution(path: &Path) -> Result<bool, SafeFsError> {
    let stat = statvfs(path).map_err(|source| SafeFsError::Io {
        action: "inspect the mount options for",
        path: path.to_path_buf(),
        source: io::Error::from_raw_os_error(source.raw_os_error()),
    })?;
    Ok(stat.f_flag.contains(StatVfsMountFlags::NOEXEC))
}

pub fn validate_nfs_local_home(
    account_home: &Path,
    local_home: &Path,
) -> Result<PathBuf, SafeFsError> {
    let account_home = validate_owned_directory(account_home)?;
    let local_home = validate_owned_directory(local_home)?;
    if account_home == local_home {
        return Err(SafeFsError::Conflict {
            path: local_home,
            reason: "local home must differ from account home",
        });
    }
    if stat_without_symlinks(&local_home)?.st_mode & 0o002 != 0 {
        return Err(SafeFsError::UnsafePermissions {
            path: local_home,
            required: "a local home that other users cannot write to",
        });
    }
    let kind = filesystem_kind(&local_home)?;
    require_local_filesystem(local_home, kind)
}

fn require_local_filesystem(path: PathBuf, kind: FilesystemKind) -> Result<PathBuf, SafeFsError> {
    match kind {
        FilesystemKind::Local => Ok(path),
        found => Err(SafeFsError::WrongFilesystem { path, found }),
    }
}

pub fn ensure_owned_directory(path: &Path) -> Result<PathBuf, SafeFsError> {
    use rustix::fs::mkdirat;

    validate_absolute_path(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => return validate_owned_directory(path),
        Ok(_) => {
            return Err(SafeFsError::UnsafeType {
                path: path.to_path_buf(),
                expected: "an owned directory",
            });
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(SafeFsError::Io {
                action: "inspect directory",
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let parent_path = path
        .parent()
        .ok_or_else(|| invalid_path(path, "directory has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid_path(path, "directory has no final name"))?;
    validate_single_component(Path::new(name))?;
    ensure_owned_directory(parent_path)?;
    let parent = DirectoryHandle::open(parent_path)?;
    match mkdirat(
        &parent.descriptor,
        Path::new(name),
        Mode::from_raw_mode(0o700),
    ) {
        Ok(()) => {}
        Err(source) if source == rustix::io::Errno::EXIST => {}
        Err(source) => {
            return Err(SafeFsError::Io {
                action: "create directory",
                path: path.to_path_buf(),
                source: io::Error::from_raw_os_error(source.raw_os_error()),
            });
        }
    }
    validate_owned_directory(path)
}

#[derive(Debug)]
pub struct DirectoryHandle {
    pub(crate) canonical: PathBuf,
    pub(crate) descriptor: OwnedFd,
}

impl DirectoryHandle {
    pub fn open(path: &Path) -> Result<Self, SafeFsError> {
        let canonical = validate_owned_directory(path)?;
        let descriptor = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|source| SafeFsError::Io {
            action: "open directory",
            path: path.to_path_buf(),
            source: io::Error::from_raw_os_error(source.raw_os_error()),
        })?;

        let descriptor_stat = fstat(&descriptor).map_err(|source| SafeFsError::Io {
            action: "inspect opened directory",
            path: path.to_path_buf(),
            source: io::Error::from_raw_os_error(source.raw_os_error()),
        })?;
        let path_stat = stat_without_symlinks(path)?;
        if !same_inode(&descriptor_stat, &path_stat) {
            return Err(SafeFsError::ReplacementDetected {
                path: path.to_path_buf(),
            });
        }

        Ok(Self {
            canonical,
            descriptor,
        })
    }

    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical
    }

    pub fn open_regular_file(&self, relative: &Path) -> Result<File, SafeFsError> {
        validate_single_component(relative)?;
        let display_path = self.canonical.join(relative);
        let before =
            statat(&self.descriptor, relative, AtFlags::SYMLINK_NOFOLLOW).map_err(|source| {
                SafeFsError::Io {
                    action: "inspect relative file",
                    path: display_path.clone(),
                    source: io::Error::from_raw_os_error(source.raw_os_error()),
                }
            })?;
        if !FileType::from_raw_mode(before.st_mode).is_file() {
            return Err(SafeFsError::UnsafeType {
                path: display_path,
                expected: "a regular file",
            });
        }
        validate_owner(&display_path, &before)?;

        let descriptor = openat(
            &self.descriptor,
            relative,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|source| SafeFsError::Io {
            action: "open relative file",
            path: display_path.clone(),
            source: io::Error::from_raw_os_error(source.raw_os_error()),
        })?;
        let opened = fstat(&descriptor).map_err(|source| SafeFsError::Io {
            action: "inspect opened file",
            path: display_path.clone(),
            source: io::Error::from_raw_os_error(source.raw_os_error()),
        })?;
        if !same_inode(&before, &opened) {
            return Err(SafeFsError::ReplacementDetected { path: display_path });
        }
        Ok(File::from(descriptor))
    }
}

fn invalid_path(path: &Path, reason: &'static str) -> SafeFsError {
    SafeFsError::InvalidPath {
        path: path.to_path_buf(),
        reason,
    }
}

pub(crate) fn validate_single_component(path: &Path) -> Result<(), SafeFsError> {
    let mut components = path.components();
    let Some(Component::Normal(_)) = components.next() else {
        return Err(invalid_path(path, "expected one normal path component"));
    };
    if components.next().is_some() {
        return Err(invalid_path(path, "expected one normal path component"));
    }
    Ok(())
}

pub(crate) fn stat_without_symlinks(path: &Path) -> Result<Stat, SafeFsError> {
    statat(rustix::fs::CWD, path, AtFlags::SYMLINK_NOFOLLOW).map_err(|source| SafeFsError::Io {
        action: "inspect without following symlinks",
        path: path.to_path_buf(),
        source: io::Error::from_raw_os_error(source.raw_os_error()),
    })
}

fn validate_owner(path: &Path, stat: &Stat) -> Result<(), SafeFsError> {
    let expected = current_uid();
    if stat.st_uid != expected {
        return Err(SafeFsError::WrongOwner {
            path: path.to_path_buf(),
            expected,
            actual: stat.st_uid,
        });
    }
    Ok(())
}

pub(crate) fn same_inode(left: &Stat, right: &Stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn classify_filesystem_magic(magic: u64) -> FilesystemKind {
    const BTRFS: u64 = 0x9123_683e;
    const EXT: u64 = 0xef53;
    const F2FS: u64 = 0xf2f5_2010;
    const OVERLAYFS: u64 = 0x794c_7630;
    const RAMFS: u64 = 0x8584_58f6;
    const TMPFS: u64 = 0x0102_1994;
    const XFS: u64 = 0x5846_5342;
    const ZFS: u64 = 0x2fc1_2fc1;

    match magic {
        value if value == NFS_SUPER_MAGIC as u64 => FilesystemKind::Nfs,
        BTRFS | EXT | F2FS | OVERLAYFS | RAMFS | TMPFS | XFS | ZFS => FilesystemKind::Local,
        other => FilesystemKind::Unsupported(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn validates_canonical_owned_directory() {
        let context = TestContext::new();

        assert_eq!(
            validate_owned_directory(context.root()).unwrap(),
            context.root()
        );
        assert_eq!(
            validate_owned_directory(context.home()).unwrap(),
            context.home()
        );
    }

    #[test]
    fn rejects_relative_and_noncanonical_paths() {
        let context = TestContext::new();
        let alias = context.root().join("alias");
        symlink(context.home(), &alias).unwrap();

        assert!(validate_absolute_path(Path::new("relative")).is_err());
        assert!(validate_canonical_path(&alias).is_err());
    }

    #[test]
    fn rejects_unsearchable_directory() {
        let context = TestContext::new();
        let mode = std::fs::metadata(context.home())
            .unwrap()
            .permissions()
            .mode();
        let mut permissions = std::fs::metadata(context.home()).unwrap().permissions();
        permissions.set_mode(mode & !0o100);
        std::fs::set_permissions(context.home(), permissions.clone()).unwrap();

        assert!(validate_owned_directory(context.home()).is_err());
        let mut restored = permissions;
        restored.set_mode(mode);
        std::fs::set_permissions(context.home(), restored).unwrap();
    }

    #[test]
    fn directory_handle_rejects_path_escape_and_symlink() {
        let context = TestContext::new();
        let outside = context.write_fixture("outside", "do not read");
        symlink(&outside, context.root().join("escape-link")).unwrap();
        let handle = DirectoryHandle::open(context.root()).unwrap();

        assert!(handle.open_regular_file(Path::new("../outside")).is_err());
        assert!(handle.open_regular_file(Path::new("escape-link")).is_err());
    }

    #[test]
    fn detects_local_test_filesystem() {
        let context = TestContext::new();

        assert_eq!(
            filesystem_kind(context.root()).unwrap(),
            FilesystemKind::Local
        );
    }

    #[test]
    fn classifies_known_and_unknown_filesystems_safely() {
        assert_eq!(
            classify_filesystem_magic(NFS_SUPER_MAGIC as u64),
            FilesystemKind::Nfs
        );
        assert_eq!(
            classify_filesystem_magic(0x794c_7630),
            FilesystemKind::Local
        );
        assert_eq!(
            classify_filesystem_magic(0xffff_ffff),
            FilesystemKind::Unsupported(0xffff_ffff)
        );
    }

    #[test]
    fn validates_distinct_local_home() {
        let context = TestContext::new();
        let local_home = context.root().join("local-home");
        std::fs::create_dir(&local_home).unwrap();

        assert_eq!(
            validate_nfs_local_home(context.home(), &local_home).unwrap(),
            local_home
        );
        assert!(validate_nfs_local_home(context.home(), context.home()).is_err());

        std::fs::set_permissions(&local_home, PermissionsExt::from_mode(0o777)).unwrap();
        assert!(matches!(
            validate_nfs_local_home(context.home(), &local_home),
            Err(SafeFsError::UnsafePermissions { .. })
        ));
    }

    #[test]
    fn creates_owned_directory_without_following_symlinks() {
        let context = TestContext::new();
        let path = context.root().join("one/two/three");

        assert_eq!(ensure_owned_directory(&path).unwrap(), path);
        let alias = context.root().join("alias");
        symlink(context.home(), &alias).unwrap();
        assert!(ensure_owned_directory(&alias.join("child")).is_err());
    }

    #[test]
    fn a_path_that_cannot_be_inspected_is_not_reported_as_free() {
        use std::os::unix::fs::PermissionsExt;

        let context = TestContext::new();
        let file = context.write_fixture("directory/file", "");
        let directory = file.parent().unwrap();
        assert!(try_path_is_occupied(&file).unwrap());
        assert!(!try_path_is_occupied(&directory.join("missing")).unwrap());
        assert!(!try_path_is_occupied(&file.join("below")).unwrap());
        if current_uid() == 0 {
            return;
        }
        let set_mode = |mode| {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o600);
        let result = try_path_is_occupied(&file);
        set_mode(0o700);
        assert!(result.is_err());
    }

    #[test]
    fn a_path_of_another_user_is_refused() {
        // Root owns the system paths used here as foreign ones.
        if current_uid() == 0 {
            return;
        }
        let is_foreign = |error| matches!(error, SafeFsError::WrongOwner { actual: 0, .. });
        let directory = Path::new("/etc");
        assert!(is_foreign(validate_owned_directory(directory).unwrap_err()));
        assert!(is_foreign(
            validate_owned_regular_file(&directory.join("passwd")).unwrap_err()
        ));

        // The handle refuses a foreign directory itself, so build one to reach the file check.
        let handle = DirectoryHandle {
            canonical: directory.to_path_buf(),
            descriptor: open(directory, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap(),
        };
        assert!(is_foreign(
            handle.open_regular_file(Path::new("passwd")).unwrap_err()
        ));
    }

    #[test]
    fn a_noexec_mount_is_recognized() {
        let context = TestContext::new();
        assert!(!forbids_execution(context.home()).unwrap());
        assert!(forbids_execution(Path::new("/proc")).unwrap());
    }

    #[test]
    fn only_a_local_filesystem_can_hold_the_local_home() {
        let path = PathBuf::from("/local/home");
        require_local_filesystem(path.clone(), FilesystemKind::Local).unwrap();
        for kind in [FilesystemKind::Nfs, FilesystemKind::Unsupported(1)] {
            assert!(matches!(
                require_local_filesystem(path.clone(), kind),
                Err(SafeFsError::WrongFilesystem { .. })
            ));
        }
    }
}
