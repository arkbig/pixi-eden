use eden_core::safe_fs::{SafeFsError, validate_nfs_local_home};
use std::path::{Path, PathBuf};

pub fn validate_local_home(account_home: &Path, local_home: &Path) -> Result<PathBuf, SafeFsError> {
    validate_nfs_local_home(account_home, local_home)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;

    #[test]
    fn uses_the_shared_local_home_contract() {
        let context = TestContext::new();
        let local_home = context.root().join("local-home");
        std::fs::create_dir(&local_home).unwrap();

        assert_eq!(
            validate_local_home(context.home(), &local_home).unwrap(),
            local_home
        );
        assert!(validate_local_home(context.home(), context.home()).is_err());
    }
}
