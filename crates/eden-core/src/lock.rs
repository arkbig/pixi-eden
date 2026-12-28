use crate::atomic::{TEMPORARY_PREFIX, create_temporary_file};
use crate::process::{ProcessIdentity, ProcessStatus};
use crate::safe_fs::{DirectoryHandle, SafeFsError, current_uid, same_inode};
use crate::{AppError, ErrorKind};
use rustix::fs::{AtFlags, FileType, Stat, fstat, linkat, statat, unlinkat};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MIN_BACKOFF: Duration = Duration::from_millis(2);
const MAX_BACKOFF: Duration = Duration::from_millis(100);
/// The age after which a file that exists only for a few system calls must stem from a crash.
const ABANDONED_AFTER_MS: u128 = 60_000;

/// What a lock protects, which determines how long it can legitimately be held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockKind {
    /// Millisecond-scale lease registry updates.
    Registry,
    /// One dotfiles apply, including user scripts.
    Apply,
    /// One install, uninstall, or prune, including downloads.
    Operation,
}

impl LockKind {
    /// How long to wait for the current holder before giving up.
    const fn wait(self, holder: LockStatus) -> Duration {
        match (self, holder) {
            // Many commands that start at once queue here, and each running one finishes soon.
            (Self::Registry, LockStatus::Live) | (Self::Apply, _) => Duration::from_secs(60),
            (Self::Registry | Self::Operation, _) => Duration::from_secs(10),
        }
    }

    /// The age after which a holder that cannot be judged from this host is presumed dead.
    const fn unverifiable_after_ms(self) -> u128 {
        match self {
            Self::Registry => 5 * 60 * 1000,
            Self::Apply | Self::Operation => 60 * 60 * 1000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStatus {
    Live,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LockRecord {
    kind: LockKind,
    process: ProcessIdentity,
    acquired_unix_ms: u128,
}

#[derive(Debug)]
pub enum LockError {
    Unavailable {
        path: PathBuf,
        kind: LockKind,
        status: LockStatus,
        holder: Option<ProcessIdentity>,
    },
    Lost {
        path: PathBuf,
    },
    Unsafe {
        path: PathBuf,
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
            Self::Unavailable {
                path,
                kind,
                status,
                holder,
            } => {
                write!(formatter, "timed out waiting for {}", path.display())?;
                match (status, holder) {
                    (LockStatus::Live, Some(holder)) => {
                        write!(formatter, "; it is held by running process {}", holder.pid)
                    }
                    (_, Some(holder)) => write!(
                        formatter,
                        "; it is held by process {} on another host or container ({}); if that process has ended, run the same command there, or wait until the lock is {} minutes old and retry here",
                        holder.pid,
                        holder.host,
                        kind.unverifiable_after_ms() / 60_000
                    ),
                    (_, None) => write!(
                        formatter,
                        "; its record is unreadable; retry once the lock is {} minutes old",
                        kind.unverifiable_after_ms() / 60_000
                    ),
                }
            }
            Self::Lost { path } => write!(formatter, "lock was lost: {}", path.display()),
            Self::Unsafe { path } => write!(
                formatter,
                "lock path is not an owned regular file: {}",
                path.display()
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

/// An exclusive lock file that works across processes, hosts, and NFS.
///
/// The complete record is written to a temporary file and hard-linked into place, so a visible
/// lock always names its holder. A lock whose holder provably exited is taken over.
#[derive(Debug)]
pub struct ShortLock {
    path: PathBuf,
    name: PathBuf,
    parent: DirectoryHandle,
    /// Kept open so that the inode number cannot be reused while the lock is held.
    _file: File,
    stat: Stat,
    released: bool,
}

struct ExistingLock {
    stat: Stat,
    status: LockStatus,
    holder: Option<ProcessIdentity>,
}

impl ShortLock {
    /// Acquire the lock, waiting a bounded time for the current holder.
    pub fn acquire(path: &Path, kind: LockKind) -> Result<Self, LockError> {
        Self::acquire_within(path, kind, |holder| kind.wait(holder))
    }

    fn acquire_within(
        path: &Path,
        kind: LockKind,
        wait: impl Fn(LockStatus) -> Duration,
    ) -> Result<Self, LockError> {
        let (parent_path, name) = crate::safe_fs::split_path(path)?;
        let parent = DirectoryHandle::open(parent_path)?;
        let started = Instant::now();
        let mut backoff = MIN_BACKOFF;
        loop {
            let existing = inspect(&parent, name, path, kind)?;
            let Some(existing) = existing else {
                if let Some(lock) = try_create(&parent, name, path, kind)? {
                    // Only this lock lives in a directory that no uninstall removes.
                    if kind == LockKind::Operation {
                        remove_abandoned(&parent, name, path, ABANDONED_AFTER_MS)?;
                    }
                    return Ok(lock);
                }
                continue;
            };
            if existing.status == LockStatus::Stale
                && take_over(&parent, name, path, kind, &existing.stat)?
            {
                continue;
            }
            let remaining = wait(existing.status).saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(LockError::Unavailable {
                    path: path.to_path_buf(),
                    kind,
                    status: existing.status,
                    holder: existing.holder,
                });
            }
            std::thread::sleep(jittered(backoff).min(remaining));
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// Require that the lock is still held.
    ///
    /// Another host may presume the holder dead, for example after this one was suspended, so
    /// a long operation checks this right before it changes what the lock protects.
    pub fn verify(&self) -> Result<(), LockError> {
        let current = stat_optional(&self.parent, &self.name, &self.path)?;
        if current.is_some_and(|current| same_inode(&current, &self.stat)) {
            Ok(())
        } else {
            Err(LockError::Lost {
                path: self.path.clone(),
            })
        }
    }

    pub fn release(mut self) -> Result<(), LockError> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> Result<(), LockError> {
        self.released = true;
        self.verify()?;
        unlink(&self.parent, &self.name, &self.path)
    }
}

impl Drop for ShortLock {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.release_inner();
        }
    }
}

fn try_create(
    parent: &DirectoryHandle,
    name: &Path,
    path: &Path,
    kind: LockKind,
) -> Result<Option<ShortLock>, LockError> {
    let record = LockRecord {
        kind,
        process: ProcessIdentity::current().map_err(|source| LockError::Io {
            action: "identify the current process for",
            path: path.to_path_buf(),
            source,
        })?,
        acquired_unix_ms: now_ms(),
    };
    let contents = serde_json::to_vec(&record).map_err(LockError::Encode)?;
    let (temporary, _) = create_temporary_file(parent, parent.canonical_path(), &contents, 0o600)?;
    let linked = (|| {
        let file = parent.open_regular_file(&temporary)?;
        let stat = fstat(&file).map_err(|error| io_error("inspect", path, error))?;
        match linkat(
            &parent.descriptor,
            &temporary,
            &parent.descriptor,
            name,
            AtFlags::empty(),
        ) {
            Ok(()) => Ok(Some((file, stat))),
            // An NFS client may retry a link that already succeeded and report EEXIST.
            Err(rustix::io::Errno::EXIST) => Ok(stat_optional(parent, name, path)?
                .is_some_and(|current| same_inode(&current, &stat))
                .then_some((file, stat))),
            Err(error) => Err(io_error("create lock", path, error)),
        }
    })();
    let unlinked = unlink(parent, &temporary, path);
    let Some((file, stat)) = linked? else {
        unlinked?;
        return Ok(None);
    };
    let lock = ShortLock {
        path: path.to_path_buf(),
        name: name.to_path_buf(),
        parent: DirectoryHandle::open(parent.canonical_path())?,
        _file: file,
        stat,
        released: false,
    };
    unlinked?;
    Ok(Some(lock))
}

/// Remove a stale lock, returning whether the caller may retry immediately.
///
/// Linking the stale lock to a claim named after its inode elects exactly one remover. Without
/// the claim, a second process could delete the lock that the first one just acquired.
fn take_over(
    parent: &DirectoryHandle,
    name: &Path,
    path: &Path,
    kind: LockKind,
    stale: &Stat,
) -> Result<bool, LockError> {
    let claim = PathBuf::from(format!("{}.stale-{}", name.to_string_lossy(), stale.st_ino));
    match linkat(
        &parent.descriptor,
        name,
        &parent.descriptor,
        &claim,
        AtFlags::empty(),
    ) {
        Ok(()) => {}
        Err(rustix::io::Errno::NOENT) => return Ok(true),
        Err(rustix::io::Errno::EXIST) => {
            // The claimer needs only a few system calls, so an old claim means that it crashed.
            if let Some(stat) = stat_optional(parent, &claim, path)? {
                if now_ms().saturating_sub(stat_ms(stat.st_ctime)) >= ABANDONED_AFTER_MS {
                    unlink(parent, &claim, path)?;
                }
            }
            return Ok(false);
        }
        Err(error) => return Err(io_error("claim stale lock", path, error)),
    }
    let still_stale = inspect(parent, &claim, path, kind)
        .map(|claimed| claimed.is_some_and(|claimed| claimed.status == LockStatus::Stale));
    let removed = match still_stale {
        Ok(true) => unlink(parent, name, path),
        Ok(false) => Ok(()),
        Err(error) => Err(error),
    };
    unlink(parent, &claim, path)?;
    removed.map(|()| true)
}

/// Remove temporary files and claims that crashed processes left beside the lock.
fn remove_abandoned(
    parent: &DirectoryHandle,
    name: &Path,
    path: &Path,
    minimum_age_ms: u128,
) -> Result<(), LockError> {
    let claim_prefix = format!("{}.stale-", name.to_string_lossy());
    let failed = |source| LockError::Io {
        action: "list the directory of",
        path: path.to_path_buf(),
        source,
    };
    for entry in std::fs::read_dir(parent.canonical_path()).map_err(failed)? {
        let entry = PathBuf::from(entry.map_err(failed)?.file_name());
        let text = entry.to_string_lossy();
        if !text.starts_with(TEMPORARY_PREFIX) && !text.starts_with(&claim_prefix) {
            continue;
        }
        let abandoned = stat_optional(parent, &entry, path)?.is_some_and(|stat| {
            FileType::from_raw_mode(stat.st_mode).is_file()
                && stat.st_uid == current_uid()
                && now_ms().saturating_sub(stat_ms(stat.st_ctime)) >= minimum_age_ms
        });
        if abandoned {
            unlink(parent, &entry, path)?;
        }
    }
    Ok(())
}

fn inspect(
    parent: &DirectoryHandle,
    name: &Path,
    path: &Path,
    kind: LockKind,
) -> Result<Option<ExistingLock>, LockError> {
    let Some(stat) = stat_optional(parent, name, path)? else {
        return Ok(None);
    };
    if !FileType::from_raw_mode(stat.st_mode).is_file() || stat.st_uid != current_uid() {
        return Err(LockError::Unsafe {
            path: path.to_path_buf(),
        });
    }
    let mut contents = Vec::new();
    let read = parent.open_regular_file(name).and_then(|mut file| {
        file.read_to_end(&mut contents)
            .map_err(|source| SafeFsError::Io {
                action: "read lock",
                path: path.to_path_buf(),
                source,
            })
    });
    if let Err(error) = read {
        // The holder may have released the lock since the stat above.
        return match stat_optional(parent, name, path)? {
            Some(current) if same_inode(&current, &stat) => Err(error.into()),
            _ => Ok(None),
        };
    }
    let record = serde_json::from_slice::<LockRecord>(&contents).ok();
    let process = record.as_ref().map(|record| record.process.status());
    let acquired = record
        .as_ref()
        .map_or_else(|| stat_ms(stat.st_mtime), |record| record.acquired_unix_ms);
    let status = match process {
        Some(ProcessStatus::Live) => LockStatus::Live,
        Some(ProcessStatus::Exited) => LockStatus::Stale,
        Some(ProcessStatus::Unknown) | None => {
            if now_ms().saturating_sub(acquired) >= kind.unverifiable_after_ms() {
                LockStatus::Stale
            } else {
                LockStatus::Unknown
            }
        }
    };
    Ok(Some(ExistingLock {
        stat,
        status,
        holder: record.map(|record| record.process),
    }))
}

fn stat_optional(
    parent: &DirectoryHandle,
    name: &Path,
    path: &Path,
) -> Result<Option<Stat>, LockError> {
    match statat(&parent.descriptor, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(io_error("inspect lock", path, error)),
    }
}

fn unlink(parent: &DirectoryHandle, name: &Path, path: &Path) -> Result<(), LockError> {
    match unlinkat(&parent.descriptor, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(io_error("remove lock", path, error)),
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn stat_ms(seconds: i64) -> u128 {
    u128::try_from(seconds).unwrap_or_default() * 1000
}

/// Spread waiters out so that they do not retry in lockstep.
fn jittered(backoff: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    backoff / 2 + backoff.mul_f64(f64::from(nanos % 1000) / 1000.0)
}

fn io_error(action: &'static str, path: &Path, source: rustix::io::Errno) -> LockError {
    LockError::Io {
        action,
        path: path.to_path_buf(),
        source: source.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn write_lock(path: &Path, edit: impl FnOnce(&mut LockRecord)) {
        let mut record = LockRecord {
            kind: LockKind::Registry,
            process: ProcessIdentity::current().unwrap(),
            acquired_unix_ms: now_ms(),
        };
        edit(&mut record);
        std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    }

    fn acquire_now(path: &Path, kind: LockKind) -> Result<ShortLock, LockError> {
        ShortLock::acquire_within(path, kind, |_| Duration::ZERO)
    }

    fn entry_count(context: &TestContext) -> usize {
        std::fs::read_dir(context.home()).unwrap().count()
    }

    #[test]
    fn excludes_other_holders_until_released() {
        let context = TestContext::new();
        let path = context.home().join("state.lock");
        let lock = acquire_now(&path, LockKind::Registry).unwrap();

        let error = acquire_now(&path, LockKind::Registry).unwrap_err();
        assert!(matches!(
            error,
            LockError::Unavailable {
                status: LockStatus::Live,
                ..
            }
        ));
        assert!(error.to_string().contains("held by running process"));

        lock.release().unwrap();
        drop(acquire_now(&path, LockKind::Registry).unwrap());
        assert_eq!(entry_count(&context), 0);
    }

    #[test]
    fn concurrent_acquirers_wait_instead_of_failing() {
        let context = TestContext::new();
        let path = context.home().join("state.lock");
        // Start from a stale lock so that takeover races are covered as well.
        write_lock(&path, |record| record.process.pid = 999_999_999);
        let holders = AtomicU32::new(0);

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..25 {
                        let lock = ShortLock::acquire(&path, LockKind::Registry).unwrap();
                        assert_eq!(holders.fetch_add(1, Ordering::SeqCst), 0);
                        holders.fetch_sub(1, Ordering::SeqCst);
                        lock.release().unwrap();
                    }
                });
            }
        });

        assert_eq!(entry_count(&context), 0);
    }

    #[test]
    fn takes_over_locks_whose_holder_exited_or_rebooted() {
        let context = TestContext::new();
        let path = context.home().join("apply.lock");

        write_lock(&path, |record| record.process.pid = 999_999_999);
        drop(acquire_now(&path, LockKind::Apply).unwrap());

        if crate::machine::machine_id().is_some() {
            write_lock(&path, |record| {
                record.process.boot_id = "previous-boot".to_owned()
            });
            drop(acquire_now(&path, LockKind::Apply).unwrap());
        }
        assert_eq!(entry_count(&context), 0);
    }

    #[test]
    fn unverifiable_holders_are_presumed_dead_only_after_a_bounded_time() {
        let context = TestContext::new();
        let path = context.home().join("operation.lock");
        let other_host = |record: &mut LockRecord| {
            record.process.host = "other-host".to_owned();
            record.process.boot_id = "other-boot".to_owned();
        };

        write_lock(&path, other_host);
        let error = acquire_now(&path, LockKind::Operation).unwrap_err();
        assert!(matches!(
            error,
            LockError::Unavailable {
                status: LockStatus::Unknown,
                ..
            }
        ));
        assert!(error.to_string().contains("(other-host)"));
        assert!(
            error
                .to_string()
                .contains("until the lock is 60 minutes old")
        );

        write_lock(&path, |record| {
            other_host(record);
            record.acquired_unix_ms = 1;
        });
        drop(acquire_now(&path, LockKind::Operation).unwrap());
    }

    #[test]
    fn unreadable_records_and_unsafe_paths_are_never_taken_over_early() {
        let context = TestContext::new();
        let path = context.home().join("publish.lock");
        std::fs::write(&path, b"{broken").unwrap();
        assert!(matches!(
            acquire_now(&path, LockKind::Operation),
            Err(LockError::Unavailable {
                status: LockStatus::Unknown,
                holder: None,
                ..
            })
        ));
        assert!(path.exists());

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            acquire_now(&path, LockKind::Operation),
            Err(LockError::Unsafe { .. })
        ));
    }

    #[test]
    fn a_fresh_claim_blocks_other_removers_of_the_same_stale_lock() {
        let context = TestContext::new();
        let path = context.home().join("state.lock");
        write_lock(&path, |record| record.process.pid = 999_999_999);
        let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap());
        let claim = context.home().join(format!("state.lock.stale-{inode}"));
        std::fs::hard_link(&path, &claim).unwrap();

        assert!(acquire_now(&path, LockKind::Registry).is_err());
        assert!(path.exists() && claim.exists());
    }

    #[test]
    fn leftovers_of_crashed_processes_are_removed_once_they_are_old() {
        let context = TestContext::new();
        let path = context.home().join("operation.lock");
        let leftovers = [".eden-tmp-1-2-3", "operation.lock.stale-4"];
        let unrelated = ["other.lock.stale-4", "notes"];
        for name in leftovers.iter().chain(&unrelated) {
            std::fs::write(context.home().join(name), b"").unwrap();
        }

        drop(acquire_now(&path, LockKind::Operation).unwrap());
        assert_eq!(entry_count(&context), 4);

        let parent = DirectoryHandle::open(context.home()).unwrap();
        remove_abandoned(&parent, Path::new("operation.lock"), &path, 0).unwrap();
        for name in leftovers {
            assert!(!context.home().join(name).exists());
        }
        for name in unrelated {
            assert!(context.home().join(name).exists());
        }
    }

    #[test]
    fn release_detects_a_replaced_lock() {
        let context = TestContext::new();
        let path = context.home().join("state.lock");
        let lock = acquire_now(&path, LockKind::Registry).unwrap();
        lock.verify().unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"{replacement").unwrap();

        assert!(matches!(lock.verify(), Err(LockError::Lost { .. })));
        assert!(matches!(lock.release(), Err(LockError::Lost { .. })));
        assert!(path.exists());
    }

    #[test]
    fn only_a_running_holder_of_the_registry_is_waited_for_longer() {
        let wait = |kind: LockKind, holder| kind.wait(holder).as_secs();
        assert_eq!(wait(LockKind::Registry, LockStatus::Live), 60);
        for holder in [LockStatus::Unknown, LockStatus::Stale] {
            assert_eq!(wait(LockKind::Registry, holder), 10);
        }
        assert_eq!(wait(LockKind::Operation, LockStatus::Live), 10);
    }

    #[test]
    fn a_replaced_or_removed_lock_is_no_longer_held() {
        let context = TestContext::new();
        let path = context.home().join("state.lock");
        let lock = acquire_now(&path, LockKind::Operation).unwrap();
        lock.verify().unwrap();

        eden_test_support::replace_file(&path);
        assert!(matches!(lock.verify(), Err(LockError::Lost { .. })));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(lock.verify(), Err(LockError::Lost { .. })));
    }
}
