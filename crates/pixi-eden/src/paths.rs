use crate::nfs;
use eden_core::environment::{account_home, environment_directory};
use eden_core::machine::{
    MACHINE_ID_VARIABLE, declare_machine_id, detect_machine_id, machine_id, machine_id_is_safe,
};
use eden_core::safe_fs::{ensure_owned_directory, path_is_occupied, try_path_is_occupied};
use eden_core::state::{HomeMode, State, load_declared};
use eden_core::{AppError, AppResult, ErrorKind};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

pub const STATE_FILE_VARIABLE: &str = "PIXI_EDEN_STATE_FILE";
pub const ACTIVE_RUNTIME_VARIABLE: &str = "PIXI_EDEN_ACTIVE_RUNTIME";

const STATE_FILE: &str = "state.json";
const TRANSACTION_FILE: &str = "install-transaction.json";
const UNINSTALL_FILE: &str = "uninstall.json";

/// Read the program that is running, even if its file was replaced or removed since.
///
/// The path is a symbolic link, which the functions for managed files refuse.
pub fn running_program() -> AppResult<Vec<u8>> {
    fs::read("/proc/self/exe").map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read the running pixi-eden: {error}"),
        )
    })
}

/// The directory that records one installation, whether or not it exists yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub state_dir: PathBuf,
}

impl Installation {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }

    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join(STATE_FILE)
    }

    pub fn transaction_file(&self) -> PathBuf {
        self.state_dir.join(TRANSACTION_FILE)
    }

    pub fn uninstall_file(&self) -> PathBuf {
        self.state_dir.join(UNINSTALL_FILE)
    }

    pub fn lease_dir(&self) -> PathBuf {
        self.state_dir.join("leases")
    }

    pub fn lock_file(&self) -> PathBuf {
        self.state_dir.join(".install.lock")
    }

    /// The registry shared by every host when this is one machine of an NFS installation.
    pub fn shared_root(&self) -> Option<&Path> {
        let machines = self.state_dir.parent()?;
        let shared_root = machines.parent()?;
        (machines.file_name() == Some(OsStr::new(nfs::MACHINES))
            && shared_root.file_name() == Some(OsStr::new(nfs::SHARED_ROOT)))
        .then_some(shared_root)
    }

    /// Whether anything is recorded here, including interrupted operations.
    pub fn exists(&self) -> AppResult<bool> {
        for path in [
            self.state_file(),
            self.transaction_file(),
            self.uninstall_file(),
        ] {
            if try_path_is_occupied(&path)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Describe an operation that must be completed before the runtime can be trusted.
    pub fn interruption(&self) -> AppResult<Option<&'static str>> {
        Ok(if try_path_is_occupied(&self.uninstall_file())? {
            Some("an uninstall was interrupted; run `pixi-eden uninstall` again to finish it")
        } else if try_path_is_occupied(&self.transaction_file())? {
            Some("an install was interrupted; run the same `pixi-eden install` again to recover")
        } else {
            None
        })
    }

    /// Load the state with every payload artifact verified.
    pub fn load(&self) -> AppResult<State> {
        let state = self.load_declared()?;
        state.validate(&self.state_dir).map_err(|error| {
            self.explain(
                error.into(),
                &format!(
                    "restore the installed files with `{}`",
                    nfs::repair_command(&state)
                ),
            )
        })?;
        Ok(state)
    }

    /// Load the state without requiring intact artifacts.
    pub fn load_declared(&self) -> AppResult<State> {
        self.require()?;
        load_declared(&self.state_file(), &self.state_dir).map_err(|error| {
            let hint = format!(
                "restore {}, or move it and the files it describes away to install again",
                self.state_file().display()
            );
            self.explain(error.into(), &hint)
        })
    }

    /// Add what to do about a state that cannot be used.
    fn explain(&self, error: AppError, hint: &str) -> AppError {
        let hint = self.interruption().ok().flatten().unwrap_or(hint);
        AppError::new(error.kind(), format!("{}; {hint}", error.message()))
    }

    fn require(&self) -> AppResult {
        if try_path_is_occupied(&self.state_file())? {
            return Ok(());
        }
        Err(AppError::new(
            ErrorKind::User,
            match self.interruption()? {
                Some(interruption) => interruption.to_owned(),
                None => {
                    let state_file = self.state_file();
                    let state_file = state_file.display();
                    match self.shared_root() {
                        Some(_) => format!(
                            "PixiEden is not installed on this machine: {state_file} does not exist; if it was installed with --machine-id, set {MACHINE_ID_VARIABLE}"
                        ),
                        None => format!("PixiEden is not installed: {state_file} does not exist"),
                    }
                }
            },
        ))
    }
}

/// Find the installation used by this process.
pub fn discover() -> AppResult<Installation> {
    if let Some(state_file) = env::var_os(STATE_FILE_VARIABLE) {
        return explicit_installation(Path::new(&state_file));
    }
    let account_home = account_home()?;
    let local = local_installation(&account_home)?;
    let shared_root = nfs::shared_root(&account_home);
    if local.exists()? || !try_path_is_occupied(&shared_root)? {
        return Ok(local);
    }
    Ok(nfs::installation(&shared_root, &resolve_machine_id(None)?))
}

pub fn local_installation(account_home: &Path) -> AppResult<Installation> {
    let state_home = environment_directory("XDG_STATE_HOME", account_home.join(".local/state"))?;
    Ok(Installation::new(state_home.join("pixi-eden")))
}

pub fn resolve_machine_id(explicit: Option<&str>) -> AppResult<String> {
    let machine_id = explicit
        .map(str::to_owned)
        .or_else(machine_id)
        .ok_or_else(|| {
            AppError::new(
                ErrorKind::System,
                format!("this host has no stable identity; set {MACHINE_ID_VARIABLE}"),
            )
        })?;
    if !machine_id_is_safe(&machine_id) {
        return Err(AppError::usage(format!("unsafe machine ID: {machine_id}")));
    }
    Ok(machine_id)
}

/// Let this process act under the machine ID of an installation.
///
/// Only NFS mode gives every host an ID of its own. Hosts that share a local installation by
/// accident read the same ID, and one of them would take the processes of the other for exited.
pub fn adopt_machine_id(home_mode: &HomeMode, machine_id: &str) {
    if *home_mode == HomeMode::Nfs || detect_machine_id().is_none() {
        declare_machine_id(machine_id);
    }
}

pub fn refuse_active_runtime(action: &str) -> AppResult {
    if env::var_os(ACTIVE_RUNTIME_VARIABLE).is_none() {
        return Ok(());
    }
    Err(AppError::new(
        ErrorKind::User,
        format!(
            "cannot {action} from an active PixiEden runtime; leave `pixi-eden shell`, or remove the `pixi-eden hook` line from your shell startup file and open a new shell"
        ),
    ))
}

fn explicit_installation(state_file: &Path) -> AppResult<Installation> {
    if !state_file.is_absolute() || state_file.file_name() != Some(OsStr::new(STATE_FILE)) {
        return Err(AppError::usage(format!(
            "{STATE_FILE_VARIABLE} must be an absolute path to {STATE_FILE}: {}",
            state_file.display()
        )));
    }
    Ok(Installation::new(
        state_file.parent().expect("a named file has a parent"),
    ))
}

/// Directories created for an operation, removed again when it fails.
#[derive(Debug, Default)]
pub struct CreatedDirectories(Vec<PathBuf>);

impl CreatedDirectories {
    pub fn ensure(&mut self, path: &Path) -> AppResult<PathBuf> {
        let missing: Vec<_> = path
            .ancestors()
            .take_while(|ancestor| !path_is_occupied(ancestor))
            .map(Path::to_path_buf)
            .collect();
        let created = ensure_owned_directory(path)?;
        self.0.extend(missing.into_iter().rev());
        Ok(created)
    }

    /// Remove the created directories that hold nothing.
    pub fn remove_empty(&self) {
        for directory in self.0.iter().rev() {
            let _ = fs::remove_dir(directory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;

    #[test]
    fn an_explicit_state_file_identifies_its_registry() {
        let machine = Path::new("/account/.local/state/pixi-eden-nfs/machines/host");
        let installation = explicit_installation(&machine.join("state.json")).unwrap();

        assert_eq!(installation.state_dir, machine);
        assert_eq!(
            installation.shared_root(),
            Some(Path::new("/account/.local/state/pixi-eden-nfs"))
        );
        assert_eq!(Installation::new("/state/pixi-eden").shared_root(), None);
        for invalid in ["state.json", "/state/other.json"] {
            assert!(explicit_installation(Path::new(invalid)).is_err());
        }
    }

    #[test]
    fn interrupted_operations_are_named_instead_of_not_installed() {
        let context = TestContext::new();
        let installation = Installation::new(context.root().join("state"));
        fs::create_dir(&installation.state_dir).unwrap();
        assert!(!installation.exists().unwrap());
        assert!(
            installation
                .load()
                .unwrap_err()
                .message()
                .contains("not installed")
        );

        fs::write(installation.uninstall_file(), b"{}").unwrap();
        assert!(installation.exists().unwrap());
        assert!(
            installation
                .load()
                .unwrap_err()
                .message()
                .contains("uninstall was interrupted")
        );
    }

    #[test]
    fn only_created_empty_directories_are_removed() {
        let context = TestContext::new();
        let mut created = CreatedDirectories::default();
        created.ensure(&context.root().join("a/b/c")).unwrap();
        created.ensure(&context.root().join("a/used")).unwrap();
        created.ensure(context.home()).unwrap();
        fs::write(context.root().join("a/used/file"), b"").unwrap();

        created.remove_empty();

        assert!(!context.root().join("a/b").exists());
        assert!(context.root().join("a/used/file").exists());
        assert!(context.home().exists());
    }
}
