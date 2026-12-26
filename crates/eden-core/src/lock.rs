use crate::atomic::{AtomicWrite, atomic_write};
use crate::safe_fs::{
    DirectoryHandle, SafeFsError, current_uid, same_inode, validate_owned_directory,
};
use crate::state::machine_id_is_safe;
use crate::{AppError, ErrorKind};
use rustix::fs::{AtFlags, Mode, Stat, fstat, fsync, mkdirat, statat, unlinkat};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const RECORD_FILE: &str = "record.json";
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockKind {
    State,
    Apply,
    Publish,
    Operation,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStatus {
    Live,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LockRecord {
    token: String,
    kind: LockKind,
    machine_id: String,
    pid: i32,
    boot_id: String,
    process_start_ticks: u64,
    owner_uid: u32,
    acquired_unix_ms: u128,
}

#[derive(Debug)]
pub enum LockError {
    Invalid(&'static str),
    Unavailable {
        path: PathBuf,
        status: LockStatus,
    },
    Lost {
        path: PathBuf,
    },
    UnsafeRecord {
        path: PathBuf,
    },
    CleanupFailed {
        original: Box<LockError>,
        cleanup: Box<LockError>,
    },
    Filesystem(SafeFsError),
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    Encode(serde_json::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(formatter, "invalid lock request: {reason}"),
            Self::Unavailable { path, status } => write!(
                formatter,
                "lock is {status:?} and unavailable: {}",
                path.display()
            ),
            Self::Lost { path } => write!(formatter, "lock was lost: {}", path.display()),
            Self::UnsafeRecord { path } => {
                write!(formatter, "lock record is unsafe: {}", path.display())
            }
            Self::CleanupFailed { original, cleanup } => write!(
                formatter,
                "lock acquisition failed ({original}); cleanup also failed: {cleanup}"
            ),
            Self::Filesystem(error) => write!(formatter, "{error}"),
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "could not {action} {}: {source}", path.display()),
            Self::Encode(error) => write!(formatter, "could not encode lock record: {error}"),
        }
    }
}

impl std::error::Error for LockError {}

impl From<SafeFsError> for LockError {
    fn from(error: SafeFsError) -> Self {
        Self::Filesystem(error)
    }
}

impl From<LockError> for AppError {
    fn from(error: LockError) -> Self {
        Self::new(ErrorKind::System, error.to_string())
    }
}

#[derive(Debug)]
pub struct ShortLock {
    path: PathBuf,
    parent_name: PathBuf,
    parent: DirectoryHandle,
    directory: DirectoryHandle,
    record: LockRecord,
    directory_stat: Stat,
}

impl ShortLock {
    pub fn acquire(path: &Path, kind: LockKind, machine_id: &str) -> Result<Self, LockError> {
        if !machine_id_is_safe(machine_id) {
            return Err(LockError::Invalid("machine ID is unsafe"));
        }
        let (parent_path, name) = split_lock_path(path)?;
        let parent = DirectoryHandle::open(parent_path)?;
        match mkdirat(&parent.descriptor, name, Mode::from_raw_mode(0o700)) {
            Ok(()) => {}
            Err(error) if error == rustix::io::Errno::EXIST => {
                return Err(LockError::Unavailable {
                    path: path.to_path_buf(),
                    status: lock_status(path)?,
                });
            }
            Err(error) => {
                return Err(io_error("create lock directory", path, error));
            }
        }

        let directory_result = (|| {
            let directory = DirectoryHandle::open(path)?;
            let directory_stat = statat(&parent.descriptor, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|error| io_error("inspect lock directory", path, error))?;
            let record = LockRecord::for_current(kind, machine_id)?;
            let serialized = serde_json::to_vec(&record).map_err(LockError::Encode)?;
            atomic_write(AtomicWrite::new(
                &path.join(RECORD_FILE),
                &serialized,
                0o600,
            ))?;
            fsync(&directory.descriptor)
                .map_err(|error| io_error("sync lock record", path, error))?;
            fsync(&parent.descriptor)
                .map_err(|error| io_error("sync lock parent", parent_path, error))?;
            Ok(Self {
                path: path.to_path_buf(),
                parent_name: name.to_path_buf(),
                parent,
                directory,
                record,
                directory_stat,
            })
        })();

        match directory_result {
            Ok(lock) => Ok(lock),
            Err(original) => match remove_empty_lock_directory(path) {
                Ok(()) => Err(original),
                Err(cleanup) => Err(LockError::CleanupFailed {
                    original: Box::new(original),
                    cleanup: Box::new(cleanup),
                }),
            },
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn release(mut self) -> Result<(), LockError> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> Result<(), LockError> {
        let current = statat(
            &self.parent.descriptor,
            &self.parent_name,
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|_| LockError::Lost {
            path: self.path.clone(),
        })?;
        if !same_inode(&current, &self.directory_stat) {
            return Err(LockError::Lost {
                path: self.path.clone(),
            });
        }
        let record = read_record(&self.path, &self.directory)?;
        if record != self.record {
            return Err(LockError::UnsafeRecord {
                path: self.path.clone(),
            });
        }
        unlinkat(&self.directory.descriptor, RECORD_FILE, AtFlags::empty())
            .map_err(|error| io_error("remove lock record", &self.path, error))?;
        if let Err(error) = unlinkat(
            &self.parent.descriptor,
            &self.parent_name,
            AtFlags::REMOVEDIR,
        ) {
            atomic_write(AtomicWrite::new(
                &self.path.join(RECORD_FILE),
                &serde_json::to_vec(&self.record).map_err(LockError::Encode)?,
                0o600,
            ))?;
            return Err(io_error("remove lock directory", &self.path, error));
        }
        fsync(&self.parent.descriptor).map_err(|error| {
            io_error(
                "sync lock parent after release",
                self.parent.canonical_path(),
                error,
            )
        })?;
        Ok(())
    }
}

impl LockRecord {
    fn for_current(kind: LockKind, machine_id: &str) -> Result<Self, LockError> {
        let pid = std::process::id();
        let process_start_ticks = process_start_ticks(pid).map_err(|error| LockError::Io {
            action: "read process start time",
            path: PathBuf::from(format!("/proc/{pid}/stat")),
            source: error,
        })?;
        let acquired_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| LockError::Io {
                action: "read clock",
                path: PathBuf::from("/"),
                source: std::io::Error::other(error),
            })?
            .as_millis();
        let sequence = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            token: format!("{pid}-{process_start_ticks}-{acquired_unix_ms}-{sequence}"),
            kind,
            machine_id: machine_id.to_owned(),
            pid: pid as i32,
            boot_id: read_boot_id()?,
            process_start_ticks,
            owner_uid: geteuid().as_raw(),
            acquired_unix_ms,
        })
    }
}

pub fn lock_status(path: &Path) -> Result<LockStatus, LockError> {
    let record = match read_existing_record(path) {
        Ok(record) => record,
        Err(_) => return Ok(LockStatus::Unknown),
    };
    if record.owner_uid != current_uid() {
        return Ok(LockStatus::Unknown);
    }
    let current_boot = match read_boot_id() {
        Ok(boot_id) => boot_id,
        Err(_) => return Ok(LockStatus::Unknown),
    };
    if record.boot_id != current_boot {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let stale_after_ms = match record.kind {
            LockKind::Publish => Some(300_000),
            LockKind::Operation => Some(3_600_000),
            _ => None,
        };
        if stale_after_ms
            .is_some_and(|timeout| now.saturating_sub(record.acquired_unix_ms) >= timeout)
        {
            return Ok(LockStatus::Stale);
        }
        return Ok(LockStatus::Unknown);
    }
    match process_start_ticks(record.pid as u32) {
        Ok(start_ticks) if start_ticks == record.process_start_ticks => Ok(LockStatus::Live),
        Ok(_) => Ok(LockStatus::Stale),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LockStatus::Stale),
        Err(_) => Ok(LockStatus::Unknown),
    }
}

pub fn recover_stale_lock(path: &Path) -> Result<(), LockError> {
    if lock_status(path)? != LockStatus::Stale {
        return Err(LockError::Unavailable {
            path: path.to_path_buf(),
            status: lock_status(path)?,
        });
    }
    let (parent_path, name) = split_lock_path(path)?;
    let parent = DirectoryHandle::open(parent_path)?;
    let directory = DirectoryHandle::open(path)?;
    let record_before = read_record(path, &directory)?;
    if lock_status(path)? != LockStatus::Stale {
        return Err(LockError::Unavailable {
            path: path.to_path_buf(),
            status: LockStatus::Unknown,
        });
    }
    unlinkat(&directory.descriptor, RECORD_FILE, AtFlags::empty())
        .map_err(|error| io_error("remove stale lock record", path, error))?;
    if let Err(error) = unlinkat(&parent.descriptor, name, AtFlags::REMOVEDIR) {
        atomic_write(AtomicWrite::new(
            &path.join(RECORD_FILE),
            &serde_json::to_vec(&record_before).map_err(LockError::Encode)?,
            0o600,
        ))?;
        return Err(io_error("remove stale lock directory", path, error));
    }
    fsync(&parent.descriptor)
        .map_err(|error| io_error("sync recovered lock parent", parent_path, error))
}

fn read_existing_record(path: &Path) -> Result<LockRecord, LockError> {
    validate_owned_directory(path)?;
    let directory = DirectoryHandle::open(path)?;
    read_record(path, &directory)
}

fn read_record(path: &Path, directory: &DirectoryHandle) -> Result<LockRecord, LockError> {
    let mut file = directory
        .open_regular_file(Path::new(RECORD_FILE))
        .map_err(LockError::Filesystem)?;
    let metadata = fstat(&file).map_err(|error| io_error("inspect lock record", path, error))?;
    if metadata.st_uid != current_uid() {
        return Err(LockError::UnsafeRecord {
            path: path.to_path_buf(),
        });
    }
    let mut serialized = Vec::new();
    file.read_to_end(&mut serialized)
        .map_err(|source| LockError::Io {
            action: "read lock record",
            path: path.join(RECORD_FILE),
            source,
        })?;
    let record: LockRecord =
        serde_json::from_slice(&serialized).map_err(|_| LockError::UnsafeRecord {
            path: path.to_path_buf(),
        })?;
    if record.owner_uid != current_uid() || !machine_id_is_safe(&record.machine_id) {
        return Err(LockError::UnsafeRecord {
            path: path.to_path_buf(),
        });
    }
    Ok(record)
}

pub(crate) fn process_start_ticks(pid: u32) -> Result<u64, std::io::Error> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let after_command = stat
        .rsplit_once(") ")
        .map(|(_, suffix)| suffix)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid proc stat"))?;
    after_command
        .split_whitespace()
        .nth(19)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing start time"))?
        .parse()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

pub(crate) fn read_boot_id() -> Result<String, LockError> {
    let path = Path::new("/proc/sys/kernel/random/boot_id");
    let value = fs::read_to_string(path).map_err(|source| LockError::Io {
        action: "read kernel boot ID",
        path: path.to_path_buf(),
        source,
    })?;
    let value = value.trim();
    if value.is_empty() {
        return Err(LockError::UnsafeRecord {
            path: path.to_path_buf(),
        });
    }
    Ok(value.to_owned())
}

fn split_lock_path(path: &Path) -> Result<(&Path, &Path), LockError> {
    crate::safe_fs::validate_absolute_path(path)?;
    let parent = path
        .parent()
        .ok_or(LockError::Invalid("lock path must have a parent directory"))?;
    let name = path
        .file_name()
        .map(Path::new)
        .ok_or(LockError::Invalid("lock path must have a final name"))?;
    crate::safe_fs::validate_single_component(name)?;
    Ok((parent, name))
}

fn remove_empty_lock_directory(path: &Path) -> Result<(), LockError> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(source) => Err(LockError::Io {
            action: "remove incomplete lock directory",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn io_error(action: &'static str, path: &Path, source: rustix::io::Errno) -> LockError {
    LockError::Io {
        action,
        path: path.to_path_buf(),
        source: std::io::Error::from_raw_os_error(source.raw_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;

    #[test]
    fn serializes_local_contention_and_recovery() {
        let context = TestContext::new();
        let path = context.root().join("state.lock");
        let lock = ShortLock::acquire(&path, LockKind::State, "test-machine").unwrap();

        assert_eq!(lock_status(&path).unwrap(), LockStatus::Live);
        assert!(matches!(
            ShortLock::acquire(&path, LockKind::State, "test-machine"),
            Err(LockError::Unavailable {
                status: LockStatus::Live,
                ..
            })
        ));
        lock.release().unwrap();
        assert!(!path.exists());

        ShortLock::acquire(&path, LockKind::State, "test-machine")
            .unwrap()
            .release()
            .unwrap();
    }

    #[test]
    fn recovers_only_a_verified_stale_lock() {
        let context = TestContext::new();
        let path = context.root().join("apply.lock");
        fs::create_dir(&path).unwrap();
        let record = LockRecord {
            token: "stale-token".to_owned(),
            kind: LockKind::Apply,
            machine_id: "test-machine".to_owned(),
            pid: 999_999_999,
            boot_id: read_boot_id().unwrap(),
            process_start_ticks: 1,
            owner_uid: current_uid(),
            acquired_unix_ms: 1,
        };
        std::fs::write(path.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();

        assert_eq!(lock_status(&path).unwrap(), LockStatus::Stale);
        recover_stale_lock(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn unknown_lock_is_never_recovered() {
        let context = TestContext::new();
        let path = context.root().join("publish.lock");
        fs::create_dir(&path).unwrap();
        std::fs::write(path.join(RECORD_FILE), b"{broken").unwrap();

        assert_eq!(lock_status(&path).unwrap(), LockStatus::Unknown);
        assert!(recover_stale_lock(&path).is_err());
        assert!(path.exists());
    }

    #[test]
    fn expired_publish_lock_from_other_boot_can_be_recovered() {
        let context = TestContext::new();
        let path = context.root().join("publish.lock");
        fs::create_dir(&path).unwrap();
        let record = LockRecord {
            token: "old-publish".to_owned(),
            kind: LockKind::Publish,
            machine_id: "peer-machine".to_owned(),
            pid: 999_999_999,
            boot_id: "another-boot".to_owned(),
            process_start_ticks: 1,
            owner_uid: current_uid(),
            acquired_unix_ms: 1,
        };
        std::fs::write(path.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();

        assert_eq!(lock_status(&path).unwrap(), LockStatus::Stale);
    }

    #[test]
    fn operation_lock_from_other_boot_is_only_recoverable_after_bounded_timeout() {
        let context = TestContext::new();
        let path = context.root().join("operation.lock");
        fs::create_dir(&path).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let record = LockRecord {
            token: "old-operation".to_owned(),
            kind: LockKind::Operation,
            machine_id: "peer-machine".to_owned(),
            pid: 999_999_999,
            boot_id: "another-boot".to_owned(),
            process_start_ticks: 1,
            owner_uid: current_uid(),
            acquired_unix_ms: now.saturating_sub(60_000),
        };
        std::fs::write(path.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(lock_status(&path).unwrap(), LockStatus::Unknown);

        let mut expired = record;
        expired.acquired_unix_ms = 1;
        std::fs::write(
            path.join(RECORD_FILE),
            serde_json::to_vec(&expired).unwrap(),
        )
        .unwrap();
        assert_eq!(lock_status(&path).unwrap(), LockStatus::Stale);
    }

    #[test]
    fn release_detects_lock_replacement() {
        let context = TestContext::new();
        let path = context.root().join("delete.lock");
        let lock = ShortLock::acquire(&path, LockKind::Delete, "test-machine").unwrap();
        fs::remove_file(path.join(RECORD_FILE)).unwrap();
        fs::remove_dir(&path).unwrap();
        fs::create_dir(&path).unwrap();
        std::fs::write(path.join(RECORD_FILE), b"{replacement").unwrap();

        assert!(lock.release().is_err());
        assert!(path.exists());
    }
}
