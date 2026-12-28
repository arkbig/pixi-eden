use crate::machine::machine_id_is_safe;
use crate::safe_fs::{
    SafeFsError, current_uid, read_owned_file, validate_absolute_path, validate_owned_directory,
    validate_owned_regular_file,
};
use crate::{AppError, ErrorKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeMode {
    Local,
    Nfs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub path: PathBuf,
    pub sha256: String,
    pub owner_uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseMetadata {
    pub shared_release_version: Option<String>,
    pub local_payload_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub state_version: u32,
    pub machine_id: String,
    pub home_mode: HomeMode,
    pub account_home: PathBuf,
    pub local_home: PathBuf,
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub pixi_home: PathBuf,
    pub binary: Artifact,
    pub launcher: Artifact,
    pub runtime_artifact: Artifact,
    pub pixi: Artifact,
    pub direnv: Artifact,
    pub generation: u64,
    pub release: ReleaseMetadata,
    pub managed_roots: Vec<PathBuf>,
}

#[derive(Debug)]
pub enum StateError {
    Decode(serde_json::Error),
    Invalid(&'static str),
    UnknownVersion(u32),
    HashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    OutsideManagedRoot {
        path: PathBuf,
    },
    Filesystem(SafeFsError),
    Io {
        action: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for StateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => write!(formatter, "could not decode state: {error}"),
            Self::Invalid(reason) => write!(formatter, "invalid state: {reason}"),
            Self::UnknownVersion(version) => {
                write!(formatter, "unsupported state version: {version}")
            }
            Self::HashMismatch {
                path,
                expected,
                actual,
            } => write!(
                formatter,
                "artifact hash mismatch for {}: expected {expected}, found {actual}",
                path.display()
            ),
            Self::OutsideManagedRoot { path } => write!(
                formatter,
                "path is outside all managed roots: {}",
                path.display()
            ),
            Self::Filesystem(error) => write!(formatter, "{error}"),
            Self::Io {
                action,
                path,
                source,
            } => write!(formatter, "could not {action} {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for StateError {}

impl From<SafeFsError> for StateError {
    fn from(error: SafeFsError) -> Self {
        Self::Filesystem(error)
    }
}

impl From<StateError> for AppError {
    fn from(error: StateError) -> Self {
        let kind = match error {
            StateError::Decode(_)
            | StateError::Invalid(_)
            | StateError::UnknownVersion(_)
            | StateError::HashMismatch { .. }
            | StateError::OutsideManagedRoot { .. } => ErrorKind::User,
            StateError::Filesystem(_) => ErrorKind::System,
            StateError::Io { .. } => ErrorKind::System,
        };
        Self::new(kind, error.to_string())
    }
}

impl State {
    /// Validate the installation and the integrity of every payload artifact.
    ///
    /// The launcher is excluded because `install.sh` updates it independently of the payload that
    /// it dispatches to.
    pub fn validate(&self, expected_state_dir: &Path) -> Result<(), StateError> {
        self.validate_declaration(expected_state_dir)?;
        for path in [
            &self.account_home,
            &self.local_home,
            &self.data_dir,
            &self.config_dir,
            &self.pixi_home,
        ]
        .into_iter()
        .chain(&self.managed_roots)
        {
            validate_owned_directory(path)?;
        }
        for artifact in [
            &self.binary,
            &self.runtime_artifact,
            &self.pixi,
            &self.direnv,
        ] {
            artifact.verify()?;
        }
        Ok(())
    }

    /// Validate a peer machine's NFS state without touching the peer's host-local filesystem.
    pub fn validate_peer(
        &self,
        expected_state_dir: &Path,
        expected_account_home: &Path,
        expected_machine_id: &str,
    ) -> Result<(), StateError> {
        self.validate_declaration(expected_state_dir)?;
        if self.machine_id != expected_machine_id {
            return Err(StateError::Invalid(
                "peer machine ID does not match registry entry",
            ));
        }
        if self.home_mode != HomeMode::Nfs {
            return Err(StateError::Invalid("peer state is not NFS mode"));
        }
        validate_canonical_equal(&self.account_home, expected_account_home, "account_home")
    }

    /// Validate everything the state claims without requiring its artifacts to be intact.
    pub fn validate_declaration(&self, expected_state_dir: &Path) -> Result<(), StateError> {
        if self.state_version != STATE_VERSION {
            return Err(StateError::UnknownVersion(self.state_version));
        }
        if self.generation == 0 {
            return Err(StateError::Invalid("generation must be positive"));
        }
        if !machine_id_is_safe(&self.machine_id) {
            return Err(StateError::Invalid("machine ID is unsafe"));
        }
        validate_owned_directory(expected_state_dir)?;
        validate_canonical_equal(&self.state_dir, expected_state_dir, "state_dir")?;
        for path in [
            &self.account_home,
            &self.local_home,
            &self.data_dir,
            &self.config_dir,
            &self.pixi_home,
        ]
        .into_iter()
        .chain(&self.managed_roots)
        {
            validate_normalized_path(path)?;
        }
        if self.home_mode == HomeMode::Nfs && self.account_home == self.local_home {
            return Err(StateError::Invalid(
                "NFS local home must differ from account home",
            ));
        }
        if self.managed_roots.is_empty() {
            return Err(StateError::Invalid("managed_roots is empty"));
        }
        for artifact in self.artifacts() {
            artifact.validate_declaration(&self.managed_roots)?;
        }
        Ok(())
    }

    pub fn artifacts(&self) -> [&Artifact; 5] {
        [
            &self.binary,
            &self.launcher,
            &self.runtime_artifact,
            &self.pixi,
            &self.direnv,
        ]
    }
}

impl Artifact {
    /// Verify that the file on disk is the recorded one.
    pub fn verify(&self) -> Result<(), StateError> {
        validate_owned_regular_file(&self.path)?;
        let actual = sha256_file(&self.path)?;
        if actual != self.sha256 {
            return Err(StateError::HashMismatch {
                path: self.path.clone(),
                expected: self.sha256.clone(),
                actual,
            });
        }
        Ok(())
    }

    fn validate_declaration(&self, roots: &[PathBuf]) -> Result<(), StateError> {
        validate_managed_path(&self.path, roots)?;
        if self.owner_uid != current_uid() {
            return Err(StateError::Filesystem(SafeFsError::WrongOwner {
                path: self.path.clone(),
                expected: current_uid(),
                actual: self.owner_uid,
            }));
        }
        if !sha256_is_well_formed(&self.sha256) {
            return Err(StateError::Invalid("artifact SHA-256 is malformed"));
        }
        Ok(())
    }
}

pub fn sha256_is_well_formed(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn sha256_bytes(contents: &[u8]) -> String {
    format!("{:x}", Sha256::digest(contents))
}

/// Require a normalized path below one of the managed roots.
pub fn validate_managed_path(path: &Path, roots: &[PathBuf]) -> Result<(), StateError> {
    validate_normalized_path(path)?;
    if !roots
        .iter()
        .any(|root| path != root && path.starts_with(root))
    {
        return Err(StateError::OutsideManagedRoot {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

/// Require a lexically normalized absolute path without consulting the filesystem.
fn validate_normalized_path(path: &Path) -> Result<(), StateError> {
    validate_absolute_path(path)?;
    let normalized: PathBuf = path.components().collect();
    if normalized.as_os_str() != path.as_os_str()
        || path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(StateError::Invalid("path is not normalized"));
    }
    Ok(())
}

pub fn parse(serialized: &[u8], expected_state_dir: &Path) -> Result<State, StateError> {
    let state = decode(serialized)?;
    state.validate(expected_state_dir)?;
    Ok(state)
}

/// Load the state and verify every payload artifact.
pub fn load(state_file: &Path, expected_state_dir: &Path) -> Result<State, StateError> {
    parse(&read(state_file, expected_state_dir)?, expected_state_dir)
}

/// Load the state without requiring intact artifacts, for repair, removal, and dispatch.
pub fn load_declared(state_file: &Path, expected_state_dir: &Path) -> Result<State, StateError> {
    let state = decode(&read(state_file, expected_state_dir)?)?;
    state.validate_declaration(expected_state_dir)?;
    Ok(state)
}

pub fn load_peer(
    state_file: &Path,
    expected_state_dir: &Path,
    expected_account_home: &Path,
    expected_machine_id: &str,
) -> Result<State, StateError> {
    let state = decode(&read(state_file, expected_state_dir)?)?;
    state.validate_peer(
        expected_state_dir,
        expected_account_home,
        expected_machine_id,
    )?;
    Ok(state)
}

fn decode(serialized: &[u8]) -> Result<State, StateError> {
    serde_json::from_slice(serialized).map_err(StateError::Decode)
}

fn read(state_file: &Path, expected_state_dir: &Path) -> Result<Vec<u8>, StateError> {
    validate_canonical_equal(
        state_file
            .parent()
            .ok_or(StateError::Invalid("state file path has no parent"))?,
        expected_state_dir,
        "state parent directory",
    )?;
    Ok(read_owned_file(state_file)?)
}

pub fn sha256_file(path: &Path) -> Result<String, StateError> {
    validate_owned_regular_file(path)?;
    let mut file = File::open(path).map_err(|source| StateError::Io {
        action: "open artifact",
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|source| StateError::Io {
            action: "hash artifact",
            path: path.to_path_buf(),
            source,
        })?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn validate_canonical_equal(
    actual: &Path,
    expected: &Path,
    field: &'static str,
) -> Result<(), StateError> {
    validate_owned_directory(actual)?;
    let actual = actual.canonicalize().map_err(|source| StateError::Io {
        action: "canonicalize state path",
        path: actual.to_path_buf(),
        source,
    })?;
    let expected = expected.canonicalize().map_err(|source| StateError::Io {
        action: "canonicalize expected state path",
        path: expected.to_path_buf(),
        source,
    })?;
    if actual != expected {
        return Err(StateError::Invalid(match field {
            "state_dir" => "state_dir differs from the expected state directory",
            "state parent directory" => "state file is outside the expected state directory",
            _ => "state path does not match its expected value",
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;
    use serde_json::Value;

    fn fixture(context: &TestContext) -> State {
        let data_dir = context.root().join("data");
        let config_dir = context.root().join("config");
        let state_dir = context.root().join("state-dir");
        let pixi_home = context.root().join("pixi");
        for path in [&data_dir, &config_dir, &state_dir, &pixi_home] {
            std::fs::create_dir_all(path).unwrap();
        }
        let binary_path = data_dir.join("pixi-eden");
        let launcher_path = state_dir.join("launcher/pixi-eden");
        std::fs::create_dir_all(launcher_path.parent().unwrap()).unwrap();
        let runtime_path = config_dir.join("runtime-hook.bash");
        let pixi_path = pixi_home.join("bin/pixi");
        let direnv_path = data_dir.join("bin/direnv");
        std::fs::create_dir_all(pixi_home.join("bin")).unwrap();
        std::fs::create_dir_all(data_dir.join("bin")).unwrap();
        std::fs::write(&binary_path, b"binary-v1").unwrap();
        std::fs::write(&launcher_path, b"launcher-v1").unwrap();
        std::fs::write(&runtime_path, b"runtime-v1").unwrap();
        std::fs::write(&pixi_path, b"pixi-v1").unwrap();
        std::fs::write(&direnv_path, b"direnv-v1").unwrap();
        State {
            state_version: STATE_VERSION,
            machine_id: "test-machine".to_owned(),
            home_mode: HomeMode::Local,
            account_home: context.home().to_path_buf(),
            local_home: context.home().to_path_buf(),
            data_dir: data_dir.clone(),
            config_dir: config_dir.clone(),
            state_dir: state_dir.clone(),
            pixi_home: pixi_home.clone(),
            binary: Artifact {
                path: binary_path.clone(),
                sha256: sha256_file(&binary_path).unwrap(),
                owner_uid: current_uid(),
            },
            launcher: Artifact {
                path: launcher_path.clone(),
                sha256: sha256_file(&launcher_path).unwrap(),
                owner_uid: current_uid(),
            },
            runtime_artifact: Artifact {
                path: runtime_path.clone(),
                sha256: sha256_file(&runtime_path).unwrap(),
                owner_uid: current_uid(),
            },
            pixi: Artifact {
                path: pixi_path.clone(),
                sha256: sha256_file(&pixi_path).unwrap(),
                owner_uid: current_uid(),
            },
            direnv: Artifact {
                path: direnv_path.clone(),
                sha256: sha256_file(&direnv_path).unwrap(),
                owner_uid: current_uid(),
            },
            generation: 1,
            release: ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            managed_roots: vec![
                data_dir,
                config_dir,
                state_dir,
                pixi_home,
                launcher_path.parent().unwrap().to_path_buf(),
            ],
        }
    }

    #[test]
    fn writes_and_loads_a_verified_state() {
        let context = TestContext::new();
        let state = fixture(&context);
        let state_file = state.state_dir.join("state.json");

        std::fs::write(&state_file, serde_json::to_vec(&state).unwrap()).unwrap();
        let loaded = load(&state_file, &state.state_dir).unwrap();

        assert_eq!(loaded, state);
    }

    #[test]
    fn rejects_unknown_and_incomplete_state() {
        let context = TestContext::new();
        let state = fixture(&context);
        let mut value = serde_json::to_value(&state).unwrap();
        value["state_version"] = Value::from(STATE_VERSION + 1);
        assert!(matches!(
            parse(&serde_json::to_vec(&value).unwrap(), &state.state_dir),
            Err(StateError::UnknownVersion(_))
        ));
        value["state_version"] = Value::from(STATE_VERSION);
        value.as_object_mut().unwrap().remove("runtime_artifact");
        assert!(parse(&serde_json::to_vec(&value).unwrap(), &state.state_dir).is_err());
    }

    #[test]
    fn rejects_malformed_and_noncanonical_state() {
        let context = TestContext::new();
        let state = fixture(&context);
        let alias = context.root().join("alias");
        std::os::unix::fs::symlink(&state.data_dir, &alias).unwrap();
        let mut noncanonical = state.clone();
        noncanonical.data_dir = alias;

        assert!(parse(b"{not-json", &state.state_dir).is_err());
        assert!(noncanonical.validate(&state.state_dir).is_err());
    }

    #[test]
    fn rejects_hash_mismatch_and_unmanaged_artifact() {
        let context = TestContext::new();
        let mut state = fixture(&context);
        state.binary.sha256 = "0".repeat(64);

        assert!(matches!(
            state.validate(&state.state_dir),
            Err(StateError::HashMismatch { .. })
        ));

        state = fixture(&context);
        let outside = context.write_fixture("outside", "outside");
        state.binary.path = outside;
        state.binary.sha256 = sha256_file(&state.binary.path).unwrap();
        assert!(matches!(
            state.validate(&state.state_dir),
            Err(StateError::OutsideManagedRoot { .. })
        ));
    }

    #[test]
    fn launcher_updates_and_damaged_artifacts_stay_addressable() {
        let context = TestContext::new();
        let state = fixture(&context);
        let state_file = state.state_dir.join("state.json");
        std::fs::write(&state_file, serde_json::to_vec(&state).unwrap()).unwrap();

        std::fs::write(&state.launcher.path, b"launcher-v2").unwrap();
        load(&state_file, &state.state_dir).unwrap();

        std::fs::remove_file(&state.pixi.path).unwrap();
        assert!(load(&state_file, &state.state_dir).is_err());
        assert_eq!(load_declared(&state_file, &state.state_dir).unwrap(), state);
    }

    #[test]
    fn loads_peer_nfs_state_whose_local_paths_do_not_exist_locally() {
        let context = TestContext::new();
        let account_home = context.home().to_path_buf();
        let peer_state_dir = context.root().join("shared/machines/peer-host");
        std::fs::create_dir_all(&peer_state_dir).unwrap();
        let peer_local = PathBuf::from("/nonexistent-peer-host-local-home");
        let peer_data = peer_local.join(".local/share/pixi-eden");
        let peer_config = peer_local.join(".config/pixi-eden");
        let peer_pixi = peer_data.join("pixi");
        let peer_bin = account_home.join(".local/bin");
        let hash = "a".repeat(64);
        let peer_artifact = |path: PathBuf| Artifact {
            path,
            sha256: hash.clone(),
            owner_uid: current_uid(),
        };
        let state = State {
            state_version: STATE_VERSION,
            machine_id: "peer-host".to_owned(),
            home_mode: HomeMode::Nfs,
            account_home: account_home.clone(),
            local_home: peer_local.clone(),
            data_dir: peer_data.clone(),
            config_dir: peer_config.clone(),
            state_dir: peer_state_dir.clone(),
            pixi_home: peer_pixi.clone(),
            binary: peer_artifact(peer_data.join("bin/pixi-eden")),
            launcher: peer_artifact(peer_bin.join("pixi-eden")),
            runtime_artifact: peer_artifact(peer_config.join("runtime.json")),
            pixi: peer_artifact(peer_pixi.join("bin/pixi")),
            direnv: peer_artifact(peer_data.join("bin/direnv")),
            generation: 1,
            release: ReleaseMetadata {
                shared_release_version: Some("0.10.0".to_owned()),
                local_payload_version: "0.10.0".to_owned(),
            },
            managed_roots: vec![
                peer_data,
                peer_config,
                peer_state_dir.clone(),
                peer_pixi,
                peer_bin,
            ],
        };
        let state_file = peer_state_dir.join("state.json");
        std::fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

        let loaded = load_peer(&state_file, &peer_state_dir, &account_home, "peer-host").unwrap();
        assert_eq!(loaded, state);
        assert!(load(&state_file, &peer_state_dir).is_err());
        assert!(load_peer(&state_file, &peer_state_dir, &account_home, "other-host").is_err());

        let mut malformed_path = state.clone();
        malformed_path.local_home = PathBuf::from("/tmp/../peer-home");
        assert!(
            malformed_path
                .validate_peer(&peer_state_dir, &account_home, "peer-host")
                .is_err()
        );
        malformed_path.local_home = PathBuf::from("/tmp//peer-home");
        assert!(
            malformed_path
                .validate_peer(&peer_state_dir, &account_home, "peer-host")
                .is_err()
        );
    }

    #[test]
    fn an_artifact_recorded_for_another_user_is_refused() {
        let context = TestContext::new();
        let original = fixture(&context);
        for index in 0..original.artifacts().len() {
            let mut state = original.clone();
            let artifact = [
                &mut state.binary,
                &mut state.launcher,
                &mut state.runtime_artifact,
                &mut state.pixi,
                &mut state.direnv,
            ]
            .into_iter()
            .nth(index)
            .unwrap();
            artifact.owner_uid = current_uid() + 1;

            assert!(matches!(
                parse(&serde_json::to_vec(&state).unwrap(), &state.state_dir),
                Err(StateError::Filesystem(SafeFsError::WrongOwner { .. }))
            ));
        }
    }
}
