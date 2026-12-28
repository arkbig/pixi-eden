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

/// Recover the leases that the user named, after confirmation, or none if any is unsuitable.
pub fn recover_requested_leases(
    registry: &LeaseRegistry,
    lease_ids: &[String],
    assume_yes: bool,
) -> AppResult {
    if lease_ids.is_empty() {
        return Ok(());
    }
    let mut leases = registry.list()?;
    for lease_id in lease_ids {
        let lease = leases
            .iter()
            .find(|lease| lease.record.lease_id == *lease_id)
            .ok_or_else(|| {
                AppError::new(ErrorKind::User, format!("lease was not found: {lease_id}"))
            })?;
        if lease.status == LeaseStatus::Live {
            return Err(AppError::new(
                ErrorKind::User,
                format!("the lease is in use and cannot be recovered: {lease}"),
            ));
        }
    }
    leases.retain(|lease| lease_ids.contains(&lease.record.lease_id));
    if !assume_yes {
        let list: String = leases.iter().map(|lease| format!("\n  {lease}")).collect();
        confirm(
            crate::PROGRAM,
            &format!("Have the processes of all these leases ended?{list}\n"),
            "--yes",
        )?;
    }
    for lease in leases {
        registry.recover_unverifiable_lease(&lease.path)?;
    }
    Ok(())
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
    fn only_the_named_unverifiable_leases_are_recovered() {
        let context = TestContext::new();
        let lease_dir = context.root().join("leases");
        fs::create_dir(&lease_dir).unwrap();
        let registry = LeaseRegistry::new(&lease_dir, "test-machine", 1).unwrap();
        let mut elsewhere = ProcessIdentity::current().unwrap();
        elsewhere.host = "another-host".to_owned();
        let named = [0, 1].map(|_| abandon(&registry, &context, elsewhere.clone()));
        let other = abandon(&registry, &context, elsewhere);
        let live = registry.acquire(LeaseKind::Shell).unwrap();

        let refused = recover_requested_leases(&registry, &named, false).unwrap_err();
        assert_eq!(refused.exit_code(), eden_core::EXIT_USAGE);
        for (unsuitable, reason) in [
            ("missing", "not found"),
            (live.record().lease_id.as_str(), "in use"),
        ] {
            let requested = [named[0].clone(), unsuitable.to_owned()];
            let error = recover_requested_leases(&registry, &requested, true).unwrap_err();
            assert!(error.message().contains(reason), "{error}");
        }
        assert_eq!(registry.list().unwrap().len(), 4);
        recover_requested_leases(&registry, &named, true).unwrap();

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

    #[test]
    fn a_replaced_machine_or_shared_lock_fails_verification() {
        let context = TestContext::new();
        let shared_root = nfs::shared_root(context.home());
        let installation = nfs::installation(&shared_root, "host");
        let shared_lock = shared_root
            .parent()
            .unwrap()
            .join(".pixi-eden-nfs-operation.lock");
        for lock in [installation.lock_file(), shared_lock] {
            let result = exclusively(&installation, |operation| {
                operation.verify()?;
                eden_test_support::replace_file(&lock);
                assert!(operation.verify().is_err(), "{}", lock.display());
                Ok(())
            });
            // The release notices the replacement too, and leaves the file of the new holder.
            assert!(result.is_err());
            fs::remove_file(&lock).unwrap();
        }
    }
}
