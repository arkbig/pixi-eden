use crate::nfs;
use crate::paths::{CreatedDirectories, Installation};
use eden_core::lease::{LeaseRegistry, LeaseStatus};
use eden_core::lock::{LockKind, ShortLock};
use eden_core::prompt::confirm;
use eden_core::{AppError, AppResult, ErrorKind, finish_with};
use std::path::{Path, PathBuf};

/// The locks and new directories of a running install or uninstall.
pub struct Operation<'a> {
    created: CreatedDirectories,
    locks: Vec<&'a ShortLock>,
}

impl Operation<'_> {
    /// Create a directory that is removed again when the operation fails.
    pub fn ensure(&mut self, path: &Path) -> AppResult<PathBuf> {
        self.created.ensure(path)
    }

    /// Require that every lock is still held, right before a change that cannot be undone.
    pub fn verify(&self) -> AppResult {
        for lock in &self.locks {
            lock.verify()?;
        }
        Ok(())
    }
}

/// Run an install or uninstall while excluding every conflicting one.
///
/// The shared lock is always taken before the machine lock.
pub fn exclusively<T>(
    installation: &Installation,
    operation: impl FnOnce(&mut Operation<'_>) -> AppResult<T>,
) -> AppResult<T> {
    let on_this_machine = |shared_lock: Option<&ShortLock>| {
        let mut created = CreatedDirectories::default();
        let result = created.ensure(&installation.state_dir);
        let result = result.and_then(|_| {
            let lock = ShortLock::acquire(&installation.lock_file(), LockKind::Operation)?;
            let mut running = Operation {
                created: std::mem::take(&mut created),
                locks: shared_lock.into_iter().chain([&lock]).collect(),
            };
            let result = operation(&mut running);
            created = running.created;
            finish_with(result, lock.release(), "installer lock release")
        });
        if result.is_err() {
            created.remove_empty();
        }
        result
    };
    match installation.shared_root() {
        Some(shared_root) => nfs::exclusively(shared_root, |lock| on_this_machine(Some(lock))),
        None => on_this_machine(None),
    }
}

/// Recover the single lease that the user named, after confirmation.
pub fn recover_requested_lease(
    registry: &LeaseRegistry,
    lease_id: Option<&str>,
    assume_yes: bool,
) -> AppResult {
    let Some(lease_id) = lease_id else {
        return Ok(());
    };
    let lease = registry
        .list()?
        .into_iter()
        .find(|lease| lease.record.lease_id == lease_id)
        .ok_or_else(|| {
            AppError::new(ErrorKind::User, format!("lease was not found: {lease_id}"))
        })?;
    if lease.status == LeaseStatus::Live {
        return Err(AppError::new(
            ErrorKind::User,
            format!("the lease is in use and cannot be recovered: {lease}"),
        ));
    }
    if !assume_yes {
        confirm(
            crate::PROGRAM,
            &format!("Has the process of this lease ended? {lease}"),
            "--yes",
        )?;
    }
    Ok(registry.recover_unverifiable_lease(&lease.path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_core::lease::LeaseKind;
    use eden_core::process::ProcessIdentity;
    use eden_test_support::TestContext;
    use std::fs;

    fn abandon(
        registry: &LeaseRegistry,
        context: &TestContext,
        process: ProcessIdentity,
    ) -> String {
        let guard = registry.acquire(LeaseKind::Run).unwrap();
        let mut record = guard.record().clone();
        std::mem::forget(guard);
        record.process = process;
        let path = context
            .root()
            .join("leases")
            .join(format!("{}.json", record.lease_id));
        fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
        record.lease_id
    }

    #[test]
    fn only_the_named_unverifiable_lease_is_recovered() {
        let context = TestContext::new();
        let lease_dir = context.root().join("leases");
        fs::create_dir(&lease_dir).unwrap();
        let registry = LeaseRegistry::new(&lease_dir, "test-machine", 1).unwrap();
        let mut elsewhere = ProcessIdentity::current().unwrap();
        elsewhere.host = "another-host".to_owned();
        let named = abandon(&registry, &context, elsewhere.clone());
        let other = abandon(&registry, &context, elsewhere);
        let live = registry.acquire(LeaseKind::Shell).unwrap();

        let refused = recover_requested_lease(&registry, Some(&named), false).unwrap_err();
        assert_eq!(refused.exit_code(), eden_core::EXIT_USAGE);
        assert!(recover_requested_lease(&registry, Some("missing"), true).is_err());
        assert!(
            recover_requested_lease(&registry, Some(&live.record().lease_id), true)
                .unwrap_err()
                .message()
                .contains("in use")
        );
        recover_requested_lease(&registry, Some(&named), true).unwrap();

        let mut remaining: Vec<_> = registry
            .list()
            .unwrap()
            .into_iter()
            .map(|lease| lease.record.lease_id)
            .collect();
        remaining.sort();
        let mut expected = [other, live.record().lease_id.clone()];
        expected.sort();
        assert_eq!(remaining, expected);
        live.release().unwrap();
    }

    #[test]
    fn a_failed_operation_leaves_no_state_directory() {
        let context = TestContext::new();
        let shared_root = nfs::shared_root(context.home());
        for installation in [
            Installation::new(context.root().join("state/pixi-eden")),
            nfs::installation(&shared_root, "host"),
        ] {
            let result: AppResult = exclusively(&installation, |_| {
                assert!(installation.lock_file().exists());
                Err(AppError::new(ErrorKind::External, "download failed"))
            });
            assert_eq!(result.unwrap_err().message(), "download failed");
            assert!(!installation.state_dir.exists());
        }
        assert!(!shared_root.exists());
    }
}
