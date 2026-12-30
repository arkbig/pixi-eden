use crate::atomic::{AtomicWrite, atomic_write};
use crate::lock::{LockKind, ShortLock};
use crate::machine::machine_id_is_safe;
use crate::process::{ProcessIdentity, ProcessStatus};
use crate::safe_fs::{
    DirectoryHandle, SafeFsError, current_uid, same_inode, try_path_is_occupied,
    validate_owned_directory,
};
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
}

impl LeaseKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Shell => "shell",
            Self::HookParent => "hook-parent",
            Self::Management => "management",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseStatus {
    /// The leased process is running.
    Live,
    /// The leased process provably exited; the lease is recovered automatically.
    Stale,
    /// The process cannot be judged from this host or PID namespace.
    Unknown,
}

impl fmt::Display for LeaseStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Live => "live",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseRecord {
    pub lease_id: String,
    pub kind: LeaseKind,
    pub machine_id: String,
    pub process: ProcessIdentity,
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
    pub status: LeaseStatus,
    pub record: LeaseRecord,
}

impl fmt::Display for LeaseInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} {} pid={} generation={} ({})",
            self.record.kind.as_str(),
            self.record.lease_id,
            self.record.process.pid,
            self.record.generation,
            self.status
        )
    }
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
                "an install or uninstall of generation {generation} is in progress or was interrupted; if none is running, run the same command again to finish it"
            ),
            Self::LeasesBlockDeletion { leases } => {
                write!(formatter, "the runtime is still in use:")?;
                for lease in leases {
                    write!(formatter, "\n  {lease}")?;
                }
                let mut unknown = leases
                    .iter()
                    .filter(|lease| lease.status == LeaseStatus::Unknown)
                    .peekable();
                if unknown.peek().is_some() {
                    write!(
                        formatter,
                        "\nunknown leases belong to another host or container, or to this one before the container or WSL distro restarted; once their processes have ended, run the same command with"
                    )?;
                }
                for lease in unknown {
                    write!(formatter, " --force-stale-lease {}", lease.record.lease_id)?;
                }
                Ok(())
            }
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
        let kind = match error {
            LeaseError::LeasesBlockDeletion { .. } | LeaseError::BusyDeletion { .. } => {
                ErrorKind::User
            }
            _ => ErrorKind::System,
        };
        Self::new(kind, error.to_string())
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
            self.sweep_stale_leases();
            let record = LeaseRecord::for_process(kind, pid, self)?;
            let path = self.path.join(format!("{}.json", record.lease_id));
            let serialized = serde_json::to_vec(&record).map_err(LeaseError::Encode)?;
            atomic_write(AtomicWrite::new(&path, &serialized, 0o600))?;
            let file =
                DirectoryHandle::open(&self.path)?.open_regular_file(lease_file_name(&path)?)?;
            let file_stat = fstat(&file)
                .map_err(|source| io_error("inspect registered lease", &path, source))?;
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
            let (record, status) =
                match read_and_classify_lease(&directory, &path, &self.machine_id) {
                    Ok(classified) => classified,
                    // Diagnostics list without the registry lock, so a lease may be released here.
                    Err(_) if !try_path_is_occupied(&path).map_err(LeaseError::Filesystem)? => {
                        continue;
                    }
                    Err(error) => return Err(error),
                };
            leases.push(LeaseInfo {
                path,
                status,
                record,
            });
        }
        verify_directory_identity(&self.path, &directory)?;
        Ok(leases)
    }

    /// Remove leases whose process exited, such as those of closed shells and previous boots.
    ///
    /// This is housekeeping: a lease that cannot be read must not prevent registering a new one,
    /// and `begin_deletion` still refuses it.
    fn sweep_stale_leases(&self) {
        let Ok(entries) = fs::read_dir(&self.path) else {
            return;
        };
        for entry in entries.flatten() {
            let _ = self.recover_lease_locked(&entry.path(), &[LeaseStatus::Stale]);
        }
    }

    /// Clear the marker of a crashed operation. The caller must exclude concurrent operations.
    pub fn clear_abandoned_deletion(&self) -> Result<(), LeaseError> {
        self.with_registry_lock(|| match self.read_delete_marker()? {
            Some(marker) => remove_owned_file(&self.path.join(DELETE_MARKER), &marker),
            None => Ok(()),
        })
    }

    /// Block new leases and require that none is in use.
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
                let (stale, leases): (Vec<_>, Vec<_>) = leases
                    .into_iter()
                    .partition(|lease| lease.status == LeaseStatus::Stale);
                for lease in stale {
                    self.recover_lease_locked(&lease.path, &[LeaseStatus::Stale])?;
                }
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

    /// Remove one lease that the user vouches for because it cannot be judged from here.
    pub fn recover_unverifiable_lease(&self, path: &Path) -> Result<(), LeaseError> {
        self.with_registry_lock(|| {
            self.recover_lease_locked(path, &[LeaseStatus::Stale, LeaseStatus::Unknown])
        })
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
                && record.process.pid == pid
                && record.generation == self.generation)
        })
    }

    fn recover_lease_locked(
        &self,
        path: &Path,
        recoverable: &[LeaseStatus],
    ) -> Result<(), LeaseError> {
        self.validate_lease_path(path)?;
        let directory = DirectoryHandle::open(&self.path)?;
        let (record, status) = read_and_classify_lease(&directory, path, &self.machine_id)?;
        if !recoverable.contains(&status) {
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

    fn with_registry_lock<T>(
        &self,
        operation: impl FnOnce() -> Result<T, LeaseError>,
    ) -> Result<T, LeaseError> {
        let lock = ShortLock::acquire(&self.path.join(LEASE_LOCK), LockKind::Registry)?;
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
        let process = ProcessIdentity::of(pid).map_err(|source| LeaseError::Io {
            action: "identify lease process",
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
            process,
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
    let status = match record.process.status() {
        ProcessStatus::Live => LeaseStatus::Live,
        ProcessStatus::Exited => LeaseStatus::Stale,
        ProcessStatus::Unknown => LeaseStatus::Unknown,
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
        assert_eq!(listed[0].record.generation, 1);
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

    fn leave_lease(registry: &LeaseRegistry, edit: impl FnOnce(&mut ProcessIdentity)) -> PathBuf {
        let lease = registry.acquire(LeaseKind::Shell).unwrap();
        let mut record = lease.record.clone();
        edit(&mut record.process);
        std::fs::write(&lease.path, serde_json::to_vec(&record).unwrap()).unwrap();
        lease.path
    }

    #[test]
    fn stale_leases_are_recovered_before_deletion_and_on_the_next_acquisition() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let path = leave_lease(&registry, |process| process.pid = 999_999_999);
        assert_eq!(registry.list().unwrap()[0].status, LeaseStatus::Stale);
        registry.begin_deletion().unwrap().finish().unwrap();
        assert!(!path.exists());

        // A reused PID proves the original process exited as well.
        let path = leave_lease(&registry, |process| process.start_ticks += 1);
        let lease = registry.acquire(LeaseKind::Run).unwrap();
        assert!(!path.exists());
        assert_eq!(registry.list().unwrap().len(), 1);
        lease.release().unwrap();
    }

    #[test]
    fn unverifiable_leases_block_deletion_until_the_user_recovers_them() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let path = leave_lease(&registry, |process| {
            process.pid = 999_999_999;
            process.pid_namespace = "pid:[1]".to_owned();
        });

        assert_eq!(registry.list().unwrap()[0].status, LeaseStatus::Unknown);
        let error = registry.begin_deletion().unwrap_err();
        assert!(error.to_string().contains("--force-stale-lease"));
        registry.acquire(LeaseKind::Run).unwrap().release().unwrap();
        assert!(path.exists());

        registry.recover_unverifiable_lease(&path).unwrap();
        registry.begin_deletion().unwrap().finish().unwrap();
    }

    #[test]
    fn live_leases_cannot_be_recovered_by_request() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let lease = registry.acquire(LeaseKind::Shell).unwrap();

        assert!(registry.recover_unverifiable_lease(&lease.path).is_err());
        lease.release().unwrap();
    }

    #[test]
    fn unreadable_leases_block_deletion_but_not_new_leases() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        context.write_fixture("lease-broken.json", "{broken");

        registry.acquire(LeaseKind::Run).unwrap().release().unwrap();
        assert!(registry.begin_deletion().is_err());
        assert!(!context.root().join(DELETE_MARKER).exists());
    }

    #[test]
    fn deleting_marker_survives_crash_and_resumes_only_at_same_generation() {
        let context = TestContext::new();
        let first_registry = registry(&context, 1);
        let deletion = first_registry.begin_deletion().unwrap();
        std::mem::forget(deletion);

        let resumed = first_registry.begin_deletion().unwrap();
        assert_eq!(resumed.marker.generation, 1);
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

        assert!(registry.recover_unverifiable_lease(&external).is_err());
        assert!(external.exists());
    }

    #[test]
    fn abandoned_deletion_markers_can_be_cleared() {
        let context = TestContext::new();
        std::mem::forget(registry(&context, 1).begin_deletion().unwrap());
        let next_generation = registry(&context, 2);
        assert!(next_generation.acquire(LeaseKind::Run).is_err());

        next_generation.clear_abandoned_deletion().unwrap();
        next_generation.clear_abandoned_deletion().unwrap();

        next_generation
            .acquire(LeaseKind::Run)
            .unwrap()
            .release()
            .unwrap();
    }

    #[test]
    fn concurrent_acquisitions_and_releases_all_succeed() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..5 {
                        registry.acquire(LeaseKind::Run).unwrap().release().unwrap();
                    }
                });
            }
        });
        assert!(registry.list().unwrap().is_empty());
    }

    #[test]
    fn a_lease_or_marker_of_another_user_is_refused() {
        let context = TestContext::new();
        let registry = registry(&context, 1);
        let change_owner = |path: &Path| {
            let mut record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            record["owner_uid"] = (current_uid() + 1).into();
            std::fs::write(path, record.to_string()).unwrap();
        };
        let lease = registry.acquire(LeaseKind::Run).unwrap();
        let lease_path = context
            .root()
            .join(format!("{}.json", lease.record().lease_id));
        change_owner(&lease_path);
        assert!(matches!(
            registry.list(),
            Err(LeaseError::UnknownLease { .. })
        ));

        std::fs::remove_file(&lease_path).unwrap();
        std::mem::forget(registry.begin_deletion().unwrap());
        change_owner(&context.root().join(DELETE_MARKER));
        assert!(matches!(
            registry.clear_abandoned_deletion(),
            Err(LeaseError::UnknownLease { .. })
        ));
    }
}
