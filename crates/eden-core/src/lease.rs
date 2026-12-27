use crate::atomic::{AtomicWrite, atomic_write};
use crate::lock::{LockKind, ShortLock, process_start_ticks, read_boot_id};
use crate::safe_fs::{
    DirectoryHandle, SafeFsError, current_uid, same_inode, validate_owned_directory,
};
use crate::state::machine_id_is_safe;
use crate::{AppError, ErrorKind};
use rustix::fs::{AtFlags, Stat, fstat, fsync, statat, unlinkat};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const DELETE_MARKER: &str = ".deleting.json";
const LEASE_LOCK: &str = ".lease.lock";
const LEASE_PREFIX: &str = "lease-";
static NEXT_LEASE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseKind {
    Run,
    Shell,
    HookParent,
    Management,
    Publish,
}

impl LeaseKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Shell => "shell",
            Self::HookParent => "hook-parent",
            Self::Management => "management",
            Self::Publish => "publish",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseStatus {
    Live,
    Stale,
    Unknown,
    PidReuseSuspected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRecord {
    pub lease_id: String,
    pub kind: LeaseKind,
    pub machine_id: String,
    pub pid: u32,
    pub boot_id: String,
    pub process_start_ticks: u64,
    pub generation: u64,
    pub owner_uid: u32,
    pub acquired_unix_ms: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeletingMarker {
    marker_id: String,
    generation: u64,
    machine_id: String,
    owner_uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseInfo {
    pub path: PathBuf,
    pub lease_id: String,
    pub status: LeaseStatus,
    pub generation: u64,
    pub kind: LeaseKind,
}

#[derive(Debug)]
pub enum LeaseError {
    Invalid(&'static str),
    BusyDeletion {
        generation: u64,
    },
    LeasesBlockDeletion {
        leases: Vec<LeaseInfo>,
    },
    LeaseChanged {
        path: PathBuf,
    },
    UnknownLease {
        path: PathBuf,
    },
    CleanupFailed {
        original: Box<LeaseError>,
        cleanup: Box<LeaseError>,
    },
    Lock(crate::lock::LockError),
    Filesystem(SafeFsError),
    Decode {
        path: PathBuf,
        source: serde_json::Error,
    },
    Encode(serde_json::Error),
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for LeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(formatter, "invalid lease request: {reason}"),
            Self::BusyDeletion { generation } => write!(
                formatter,
                "resource generation {generation} is marked for deletion"
            ),
            Self::LeasesBlockDeletion { leases } => write!(
                formatter,
                "deletion is blocked by {} live or unverifiable leases",
                leases.len()
            ),
            Self::LeaseChanged { path } => {
                write!(
                    formatter,
                    "lease changed during operation: {}",
                    path.display()
                )
            }
            Self::UnknownLease { path } => {
                write!(
                    formatter,
                    "lease cannot be safely classified: {}",
                    path.display()
                )
            }
            Self::CleanupFailed { original, cleanup } => write!(
                formatter,
                "lease operation failed ({original}); cleanup also failed: {cleanup}"
            ),
            Self::Lock(error) => write!(formatter, "{error}"),
            Self::Filesystem(error) => write!(formatter, "{error}"),
            Self::Decode { path, source } => write!(
                formatter,
                "could not decode lease record {}: {source}",
                path.display()
            ),
            Self::Encode(error) => write!(formatter, "could not encode lease record: {error}"),
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "could not {action} {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for LeaseError {}

impl From<SafeFsError> for LeaseError {
    fn from(error: SafeFsError) -> Self {
        Self::Filesystem(error)
    }
}

impl From<crate::lock::LockError> for LeaseError {
    fn from(error: crate::lock::LockError) -> Self {
        Self::Lock(error)
    }
}

impl From<LeaseError> for AppError {
    fn from(error: LeaseError) -> Self {
        Self::new(ErrorKind::System, error.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct LeaseRegistry {
    path: PathBuf,
    machine_id: String,
    generation: u64,
}

impl LeaseRegistry {
    pub fn new(
        path: impl Into<PathBuf>,
        machine_id: impl Into<String>,
        generation: u64,
    ) -> Result<Self, LeaseError> {
        let path = path.into();
        let machine_id = machine_id.into();
        if generation == 0 {
            return Err(LeaseError::Invalid("generation must be positive"));
        }
        if !machine_id_is_safe(&machine_id) {
            return Err(LeaseError::Invalid("machine ID is unsafe"));
        }
        validate_owned_directory(&path)?;
        Ok(Self {
            path,
            machine_id,
            generation,
        })
    }

    pub fn acquire(&self, kind: LeaseKind) -> Result<LeaseGuard, LeaseError> {
        self.acquire_for_process(kind, std::process::id())
    }

    pub fn acquire_for_process(&self, kind: LeaseKind, pid: u32) -> Result<LeaseGuard, LeaseError> {
        self.with_registry_lock(|| {
            if self.read_delete_marker()?.is_some() {
                return Err(LeaseError::BusyDeletion {
                    generation: self.generation,
                });
            }
            let record = LeaseRecord::for_process(kind, pid, self)?;
            let path = self.path.join(format!("{}.json", record.lease_id));
            let serialized = serde_json::to_vec(&record).map_err(LeaseError::Encode)?;
            atomic_write(AtomicWrite::new(&path, &serialized, 0o600))?;
            let directory = DirectoryHandle::open(&self.path)?;
            let file = directory
                .open_regular_file(lease_file_name(&path)?)
                .map_err(LeaseError::Filesystem)?;
            let file_stat = fstat(&file)
                .map_err(|source| io_error("inspect registered lease", &path, source))?;
            let loaded = read_json_file::<LeaseRecord>(&mut std::io::BufReader::new(file), &path)?;
            if loaded != record {
                return Err(LeaseError::LeaseChanged { path });
            }
            fsync(&directory.descriptor)
                .map_err(|source| io_error("sync lease registry", &self.path, source))?;
            Ok(LeaseGuard {
                registry: self.clone(),
                path,
                record,
                file_stat,
            })
        })
    }

    pub fn list(&self) -> Result<Vec<LeaseInfo>, LeaseError> {
        let directory = DirectoryHandle::open(&self.path)?;
        verify_directory_identity(&self.path, &directory)?;
        let mut leases = Vec::new();
        for entry in fs::read_dir(&self.path).map_err(|source| LeaseError::Io {
            action: "list leases",
            path: self.path.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| LeaseError::Io {
                action: "read lease entry",
                path: self.path.clone(),
                source,
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return Err(LeaseError::UnknownLease { path: entry.path() });
            };
            if !name.starts_with(LEASE_PREFIX) || !name.ends_with(".json") {
                continue;
            }
            let path = self.path.join(name);
            let (record, status) = read_and_classify_lease(&directory, &path, &self.machine_id)?;
            leases.push(LeaseInfo {
                path,
                lease_id: record.lease_id,
                status,
                generation: record.generation,
                kind: record.kind,
            });
        }
        verify_directory_identity(&self.path, &directory)?;
        Ok(leases)
    }

    pub fn begin_deletion(&self) -> Result<DeletionGuard, LeaseError> {
        self.begin_deletion_with(|_| Ok(()))
    }

    fn begin_deletion_with(
        &self,
        mut hook: impl FnMut(DeleteStep) -> Result<(), LeaseError>,
    ) -> Result<DeletionGuard, LeaseError> {
        self.with_registry_lock(|| {
            let existing_marker = self.read_delete_marker()?;
            let created_marker = existing_marker.is_none();
            let marker = match existing_marker {
                Some(marker) if marker.generation == self.generation => marker,
                Some(marker) => {
                    return Err(LeaseError::BusyDeletion {
                        generation: marker.generation,
                    });
                }
                None => DeletingMarker {
                    marker_id: new_identifier("delete"),
                    generation: self.generation,
                    machine_id: self.machine_id.clone(),
                    owner_uid: current_uid(),
                },
            };
            let marker_path = self.path.join(DELETE_MARKER);
            if created_marker {
                let serialized = serde_json::to_vec(&marker).map_err(LeaseError::Encode)?;
                atomic_write(AtomicWrite::new(&marker_path, &serialized, 0o600))?;
            }
            let operation = (|| {
                hook(DeleteStep::AfterMarker)?;
                let leases = self.list()?;
                hook(DeleteStep::AfterLeaseScan)?;
                for lease in leases.iter().filter(|lease| {
                    matches!(
                        lease.status,
                        LeaseStatus::Stale | LeaseStatus::PidReuseSuspected
                    )
                }) {
                    self.recover_stale_lease_locked(&lease.path)?;
                }
                let leases = self.list()?;
                if !leases.is_empty() {
                    return Err(LeaseError::LeasesBlockDeletion { leases });
                }
                Ok(())
            })();
            if let Err(original) = operation {
                if created_marker {
                    if let Err(cleanup) = remove_owned_file(&marker_path, &marker) {
                        return Err(LeaseError::CleanupFailed {
                            original: Box::new(original),
                            cleanup: Box::new(cleanup),
                        });
                    }
                }
                return Err(original);
            }
            Ok(DeletionGuard {
                registry: self.clone(),
                marker,
                marker_path,
            })
        })
    }

    pub fn recover_stale_lease(&self, path: &Path) -> Result<(), LeaseError> {
        self.with_registry_lock(|| self.recover_stale_lease_locked(path))
    }

    pub fn has_live_hook_parent_lease(&self, lease_id: &str, pid: u32) -> Result<bool, LeaseError> {
        self.with_registry_lock(|| {
            if !lease_id.starts_with(LEASE_PREFIX)
                || !lease_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Ok(false);
            }
            let path = self.path.join(format!("{lease_id}.json"));
            self.validate_lease_path(&path)?;
            let directory = DirectoryHandle::open(&self.path)?;
            if fs::symlink_metadata(&path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(false);
            }
            let (record, status) = read_and_classify_lease(&directory, &path, &self.machine_id)?;
            Ok(status == LeaseStatus::Live
                && record.kind == LeaseKind::HookParent
                && record.pid == pid
                && record.generation == self.generation)
        })
    }

    fn recover_stale_lease_locked(&self, path: &Path) -> Result<(), LeaseError> {
        self.validate_lease_path(path)?;
        let directory = DirectoryHandle::open(&self.path)?;
        let (record, status) = read_and_classify_lease(&directory, path, &self.machine_id)?;
        if !matches!(status, LeaseStatus::Stale | LeaseStatus::PidReuseSuspected) {
            return Err(LeaseError::UnknownLease {
                path: path.to_path_buf(),
            });
        }
        remove_owned_file(path, &record)
    }

    fn validate_lease_path(&self, path: &Path) -> Result<(), LeaseError> {
        let (parent, name) = split_parent(path)?;
        let canonical_parent = parent.canonicalize().map_err(|source| LeaseError::Io {
            action: "canonicalize lease parent",
            path: parent.to_path_buf(),
            source,
        })?;
        if canonical_parent != self.path {
            return Err(LeaseError::UnknownLease {
                path: path.to_path_buf(),
            });
        }
        if !name
            .to_str()
            .is_some_and(|name| name.starts_with(LEASE_PREFIX) && name.ends_with(".json"))
        {
            return Err(LeaseError::UnknownLease {
                path: path.to_path_buf(),
            });
        }
        Ok(())
    }

    fn read_delete_marker(&self) -> Result<Option<DeletingMarker>, LeaseError> {
        let directory = DirectoryHandle::open(&self.path)?;
        let marker_path = self.path.join(DELETE_MARKER);
        let file = match directory.open_regular_file(Path::new(DELETE_MARKER)) {
            Ok(file) => file,
            Err(SafeFsError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(LeaseError::Filesystem(error)),
        };
        let marker: DeletingMarker =
            read_json_file(&mut std::io::BufReader::new(file), &marker_path)?;
        if marker.machine_id != self.machine_id || marker.owner_uid != current_uid() {
            return Err(LeaseError::UnknownLease { path: marker_path });
        }
        Ok(Some(marker))
    }

    fn acquire_registry_lock(&self) -> Result<ShortLock, LeaseError> {
        let lock_path = self.path.join(LEASE_LOCK);
        match ShortLock::acquire(&lock_path, LockKind::State, &self.machine_id) {
            Ok(lock) => Ok(lock),
            Err(crate::lock::LockError::Unavailable {
                status: crate::lock::LockStatus::Stale,
                ..
            }) => {
                crate::lock::recover_stale_lock(&lock_path).map_err(LeaseError::Lock)?;
                ShortLock::acquire(&lock_path, LockKind::State, &self.machine_id)
                    .map_err(LeaseError::Lock)
            }
            Err(error) => Err(LeaseError::Lock(error)),
        }
    }

    fn with_registry_lock<T>(
        &self,
        operation: impl FnOnce() -> Result<T, LeaseError>,
    ) -> Result<T, LeaseError> {
        let lock = self.acquire_registry_lock()?;
        match operation() {
            Ok(result) => {
                lock.release()?;
                Ok(result)
            }
            Err(original) => match lock.release() {
                Ok(()) => Err(original),
                Err(cleanup) => Err(LeaseError::CleanupFailed {
                    original: Box::new(original),
                    cleanup: Box::new(LeaseError::Lock(cleanup)),
                }),
            },
        }
    }
}

#[derive(Debug)]
pub struct LeaseGuard {
    registry: LeaseRegistry,
    path: PathBuf,
    record: LeaseRecord,
    file_stat: Stat,
}

impl LeaseGuard {
    pub fn record(&self) -> &LeaseRecord {
        &self.record
    }

    pub fn release(self) -> Result<(), LeaseError> {
        self.registry.with_registry_lock(|| {
            let directory = DirectoryHandle::open(&self.registry.path)?;
            verify_file_identity(&directory, &self.path, &self.file_stat)?;
            remove_owned_file(&self.path, &self.record)
        })
    }
}

#[derive(Debug)]
pub struct DeletionGuard {
    registry: LeaseRegistry,
    marker: DeletingMarker,
    marker_path: PathBuf,
}

impl DeletionGuard {
    pub fn generation(&self) -> u64 {
        self.marker.generation
    }

    pub fn finish(self) -> Result<(), LeaseError> {
        self.registry
            .with_registry_lock(|| remove_owned_file(&self.marker_path, &self.marker))
    }
}

#[derive(Clone, Copy)]
enum DeleteStep {
    AfterMarker,
    AfterLeaseScan,
}

impl LeaseRecord {
    fn for_process(
        kind: LeaseKind,
        pid: u32,
        registry: &LeaseRegistry,
    ) -> Result<Self, LeaseError> {
        if pid == 0 {
            return Err(LeaseError::Invalid("process ID must be positive"));
        }
        let process_start_ticks = process_start_ticks(pid).map_err(|source| LeaseError::Io {
            action: "read lease process start time",
            path: PathBuf::from(format!("/proc/{pid}/stat")),
            source,
        })?;
        let acquired_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|source| LeaseError::Io {
                action: "read lease clock",
                path: PathBuf::from("/"),
                source: std::io::Error::other(source),
            })?
            .as_millis();
        Ok(Self {
            lease_id: new_identifier("lease"),
            kind,
            machine_id: registry.machine_id.clone(),
            pid,
            boot_id: read_boot_id()?,
            process_start_ticks,
            generation: registry.generation,
            owner_uid: current_uid(),
            acquired_unix_ms,
        })
    }
}

fn read_and_classify_lease(
    directory: &DirectoryHandle,
    path: &Path,
    expected_machine: &str,
) -> Result<(LeaseRecord, LeaseStatus), LeaseError> {
    let name = lease_file_name(path)?;
    let mut file = directory
        .open_regular_file(name)
        .map_err(|_| LeaseError::UnknownLease {
            path: path.to_path_buf(),
        })?;
    let record = read_json_file::<LeaseRecord>(&mut file, path)?;
    if record.owner_uid != current_uid()
        || record.machine_id != expected_machine
        || record.generation == 0
        || record.lease_id.is_empty()
    {
        return Err(LeaseError::UnknownLease {
            path: path.to_path_buf(),
        });
    }
    let boot_id = read_boot_id()?;
    if record.boot_id != boot_id {
        return Ok((record, LeaseStatus::Unknown));
    }
    let status = match process_start_ticks(record.pid) {
        Ok(start) if start == record.process_start_ticks => LeaseStatus::Live,
        Ok(_) => LeaseStatus::PidReuseSuspected,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => LeaseStatus::Stale,
        Err(_) => LeaseStatus::Unknown,
    };
    Ok((record, status))
}

fn read_json_file<T: for<'de> Deserialize<'de>>(
    file: &mut impl Read,
    path: &Path,
) -> Result<T, LeaseError> {
    let mut serialized = Vec::new();
    file.read_to_end(&mut serialized)
        .map_err(|source| LeaseError::Io {
            action: "read JSON record",
            path: path.to_path_buf(),
            source,
        })?;
    serde_json::from_slice(&serialized).map_err(|source| LeaseError::Decode {
        path: path.to_path_buf(),
        source,
    })
}

fn remove_owned_file<T: Serialize + DeserializeOwned>(
    path: &Path,
    expected: &T,
) -> Result<(), LeaseError> {
    let (parent, name) = split_parent(path)?;
    let directory = DirectoryHandle::open(parent)?;
    let before = statat(&directory.descriptor, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|source| io_error("inspect record before removal", path, source))?;
    let mut file = directory
        .open_regular_file(name)
        .map_err(LeaseError::Filesystem)?;
    let mut serialized = Vec::new();
    file.read_to_end(&mut serialized)
        .map_err(|source| LeaseError::Io {
            action: "verify record before removal",
            path: path.to_path_buf(),
            source,
        })?;
    let current: T = serde_json::from_slice(&serialized).map_err(|source| LeaseError::Decode {
        path: path.to_path_buf(),
        source,
    })?;
    let expected_value = serde_json::to_value(expected).map_err(LeaseError::Encode)?;
    let current_value = serde_json::to_value(current).map_err(LeaseError::Encode)?;
    if current_value != expected_value {
        return Err(LeaseError::LeaseChanged {
            path: path.to_path_buf(),
        });
    }
    let opened =
        fstat(&file).map_err(|source| io_error("reinspect record before removal", path, source))?;
    if !same_inode(&before, &opened) {
        return Err(LeaseError::LeaseChanged {
            path: path.to_path_buf(),
        });
    }
    unlinkat(&directory.descriptor, name, AtFlags::empty())
        .map_err(|source| io_error("remove verified record", path, source))?;
    fsync(&directory.descriptor).map_err(|source| io_error("sync record removal", parent, source))
}

fn verify_directory_identity(path: &Path, directory: &DirectoryHandle) -> Result<(), LeaseError> {
    let opened = fstat(&directory.descriptor)
        .map_err(|source| io_error("inspect registry directory handle", path, source))?;
    let current = crate::safe_fs::stat_without_symlinks(path).map_err(LeaseError::Filesystem)?;
    if !same_inode(&opened, &current) {
        return Err(LeaseError::LeaseChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn verify_file_identity(
    directory: &DirectoryHandle,
    path: &Path,
    expected: &Stat,
) -> Result<(), LeaseError> {
    let current = statat(
        &directory.descriptor,
        lease_file_name(path)?,
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|source| io_error("verify lease identity", path, source))?;
    if !same_inode(expected, &current) {
        return Err(LeaseError::LeaseChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn new_identifier(prefix: &str) -> String {
    let pid = std::process::id();
    let sequence = NEXT_LEASE.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("{prefix}-{pid}-{millis}-{sequence:016x}")
}

fn lease_file_name(path: &Path) -> Result<&Path, LeaseError> {
    path.file_name()
        .map(Path::new)
        .ok_or(LeaseError::Invalid("lease path has no file name"))
}

fn split_parent(path: &Path) -> Result<(&Path, &Path), LeaseError> {
    crate::safe_fs::validate_absolute_path(path)?;
    let parent = path
        .parent()
        .ok_or(LeaseError::Invalid("record path has no parent"))?;
    let name = lease_file_name(path)?;
    crate::safe_fs::validate_single_component(name)?;
    Ok((parent, name))
}

fn io_error(action: &'static str, path: &Path, source: rustix::io::Errno) -> LeaseError {
    LeaseError::Io {
        action,
        path: path.to_path_buf(),
        source: std::io::Error::from_raw_os_error(source.raw_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;

    fn registry(context: &TestContext, generation: u64) -> LeaseRegistry {
        LeaseRegistry::new(context.root(), "test-machine", generation).unwrap()
    }

    #[test]
    fn registers_lists_and_releases_live_leases() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let lease = registry.acquire(LeaseKind::Run).unwrap();
        let listed = registry.list().unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, LeaseStatus::Live);
        assert_eq!(listed[0].generation, 1);
        lease.release().unwrap();
        assert!(registry.list().unwrap().is_empty());
    }

    #[test]
    fn registers_hook_parent_lease_for_the_shell_process() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let shell_pid = std::process::id();
        let lease = registry
            .acquire_for_process(LeaseKind::HookParent, shell_pid)
            .unwrap();

        assert!(
            registry
                .has_live_hook_parent_lease(&lease.record().lease_id, shell_pid)
                .unwrap()
        );
        assert_eq!(registry.list().unwrap()[0].status, LeaseStatus::Live);
    }

    #[test]
    fn deleting_marker_blocks_new_leases() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let deletion = registry.begin_deletion().unwrap();

        assert!(matches!(
            registry.acquire(LeaseKind::Management),
            Err(LeaseError::BusyDeletion { generation: 1 })
        ));
        deletion.finish().unwrap();
        registry
            .acquire(LeaseKind::Management)
            .unwrap()
            .release()
            .unwrap();
    }

    #[test]
    fn live_lease_blocks_deletion_and_rolls_back_marker() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let lease = registry.acquire(LeaseKind::Run).unwrap();

        assert!(matches!(
            registry.begin_deletion(),
            Err(LeaseError::LeasesBlockDeletion { .. })
        ));
        assert!(!context.root().join(DELETE_MARKER).exists());
        lease.release().unwrap();
    }

    #[test]
    fn injected_failure_after_marker_rolls_back() {
        let context = TestContext::new();
        let registry = registry(&context, 1);

        let error = registry
            .begin_deletion_with(|_| Err(LeaseError::Invalid("injected")))
            .unwrap_err();

        assert!(matches!(error, LeaseError::Invalid("injected")));
        assert!(!context.root().join(DELETE_MARKER).exists());
    }

    #[test]
    fn stale_lease_is_recovered_automatically_before_deletion() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let lease = registry.acquire(LeaseKind::Shell).unwrap();
        let path = lease.path.clone();
        let mut record = lease.record.clone();
        record.pid = 999_999_999;
        record.process_start_ticks = 1;
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        std::mem::forget(lease);

        let status = registry.list().unwrap();
        assert_eq!(status[0].status, LeaseStatus::Stale);
        let deletion = registry.begin_deletion().unwrap();
        assert!(!path.exists());
        deletion.finish().unwrap();
        assert!(registry.list().unwrap().is_empty());
    }

    #[test]
    fn pid_reuse_suspected_lease_is_recoverable() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let lease = registry.acquire(LeaseKind::Shell).unwrap();
        let path = lease.path.clone();
        let mut record = lease.record.clone();
        record.process_start_ticks = 1;
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        std::mem::forget(lease);

        assert_eq!(
            registry.list().unwrap()[0].status,
            LeaseStatus::PidReuseSuspected
        );
        registry.recover_stale_lease(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn deleting_marker_survives_crash_and_resumes_only_at_same_generation() {
        let context = TestContext::new();
        let first_registry = registry(&context, 1);
        let deletion = first_registry.begin_deletion().unwrap();
        std::mem::forget(deletion);

        let resumed = first_registry.begin_deletion().unwrap();
        assert_eq!(resumed.generation(), 1);
        assert!(matches!(
            registry(&context, 2).begin_deletion(),
            Err(LeaseError::BusyDeletion { generation: 1 })
        ));
        resumed.finish().unwrap();
    }

    #[test]
    fn recovery_rejects_an_external_lease_path() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let external = context.write_fixture("external/lease-fake.json", "{}");

        assert!(registry.recover_stale_lease(&external).is_err());
        assert!(external.exists());
    }

    #[test]
    fn automatically_recovers_a_stale_registry_short_lock() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let lock_path = context.root().join(LEASE_LOCK);
        std::fs::create_dir(&lock_path).unwrap();
        let record = serde_json::json!({
            "token": "stale-lock",
            "kind": "state",
            "machine_id": "test-machine",
            "pid": 999_999_999,
            "boot_id": crate::lock::read_boot_id().unwrap(),
            "process_start_ticks": 1,
            "owner_uid": current_uid(),
            "acquired_unix_ms": 1
        });
        std::fs::write(
            lock_path.join("record.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();

        let lease = registry.acquire(LeaseKind::Run).unwrap();

        lease.release().unwrap();
        assert!(!lock_path.exists());
    }
}
