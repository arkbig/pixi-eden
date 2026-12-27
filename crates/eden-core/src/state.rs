use crate::atomic::{AtomicWrite, atomic_write};
use crate::safe_fs::{
    DirectoryHandle, SafeFsError, current_uid, validate_absolute_path, validate_owned_directory,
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
    pub release: Option<ReleaseMetadata>,
    pub managed_roots: Vec<PathBuf>,
}

#[derive(Debug)]
pub enum StateError {
    Decode(serde_json::Error),
    Encode(serde_json::Error),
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
            Self::Encode(error) => write!(formatter, "could not encode state: {error}"),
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
            StateError::Encode(_) | StateError::Io { .. } => ErrorKind::System,
        };
        Self::new(kind, error.to_string())
    }
}

impl State {
    pub fn validate(&self, expected_state_dir: &Path) -> Result<(), StateError> {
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
            &self.state_dir,
            &self.pixi_home,
        ] {
            validate_owned_directory(path)?;
        }
        if self.home_mode == HomeMode::Nfs && self.account_home == self.local_home {
            return Err(StateError::Invalid(
                "NFS local home must differ from account home",
            ));
        }

        if self.managed_roots.is_empty() {
            return Err(StateError::Invalid("managed_roots is empty"));
        }
        for root in &self.managed_roots {
            validate_owned_directory(root)?;
        }
        for artifact in [
            &self.binary,
            &self.launcher,
            &self.runtime_artifact,
            &self.pixi,
            &self.direnv,
        ] {
            validate_managed_path(&artifact.path, &self.managed_roots)?;
            validate_artifact(artifact)?;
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
        if self.state_version != STATE_VERSION {
            return Err(StateError::UnknownVersion(self.state_version));
        }
        if self.generation == 0 {
            return Err(StateError::Invalid("generation must be positive"));
        }
        if !machine_id_is_safe(&self.machine_id) || self.machine_id != expected_machine_id {
            return Err(StateError::Invalid(
                "peer machine ID does not match registry entry",
            ));
        }
        if self.home_mode != HomeMode::Nfs {
            return Err(StateError::Invalid("peer state is not NFS mode"));
        }
        validate_owned_directory(expected_state_dir)?;
        validate_canonical_equal(&self.state_dir, expected_state_dir, "state_dir")?;
        validate_canonical_equal(&self.account_home, expected_account_home, "account_home")?;

        for path in [
            &self.local_home,
            &self.data_dir,
            &self.config_dir,
            &self.pixi_home,
        ] {
            validate_peer_path(path)?;
        }
        if self.account_home == self.local_home {
            return Err(StateError::Invalid(
                "NFS local home must differ from account home",
            ));
        }
        if self.managed_roots.is_empty() {
            return Err(StateError::Invalid("managed_roots is empty"));
        }
        for root in &self.managed_roots {
            validate_peer_path(root)?;
        }
        for artifact in [
            &self.binary,
            &self.launcher,
            &self.runtime_artifact,
            &self.pixi,
            &self.direnv,
        ] {
            validate_peer_path(&artifact.path)?;
            if !self
                .managed_roots
                .iter()
                .any(|root| artifact.path.starts_with(root))
            {
                return Err(StateError::OutsideManagedRoot {
                    path: artifact.path.clone(),
                });
            }
            if artifact.owner_uid != current_uid() {
                return Err(StateError::Filesystem(SafeFsError::WrongOwner {
                    path: artifact.path.clone(),
                    expected: current_uid(),
                    actual: artifact.owner_uid,
                }));
            }
            if artifact.sha256.len() != 64
                || !artifact
                    .sha256
                    .bytes()
                    .all(|character| character.is_ascii_hexdigit())
            {
                return Err(StateError::Invalid("artifact SHA-256 is malformed"));
            }
        }
        Ok(())
    }
}

fn validate_peer_path(path: &Path) -> Result<(), StateError> {
    validate_absolute_path(path)?;
    if path.components().any(|component| {
        matches!(
            component,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )
    }) {
        return Err(StateError::Invalid(
            "peer path contains a non-canonical component",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if path
            .as_os_str()
            .as_bytes()
            .windows(2)
            .any(|bytes| bytes == b"//")
            || path.as_os_str().as_bytes().len() > 1
                && path.as_os_str().as_bytes().last() == Some(&b'/')
        {
            return Err(StateError::Invalid(
                "peer path contains a non-canonical separator",
            ));
        }
    }
    Ok(())
}

pub fn parse(serialized: &[u8], expected_state_dir: &Path) -> Result<State, StateError> {
    let state: State = serde_json::from_slice(serialized).map_err(StateError::Decode)?;
    state.validate(expected_state_dir)?;
    Ok(state)
}

pub fn load_peer(
    state_file: &Path,
    expected_state_dir: &Path,
    expected_account_home: &Path,
    expected_machine_id: &str,
) -> Result<State, StateError> {
    validate_canonical_equal(
        state_file
            .parent()
            .ok_or(StateError::Invalid("state file path has no parent"))?,
        expected_state_dir,
        "state parent directory",
    )?;
    validate_owned_regular_file(state_file)?;
    let (parent, file_name) = split_file(state_file)?;
    let handle = DirectoryHandle::open(parent)?;
    let mut file: File = handle
        .open_regular_file(file_name)
        .map_err(StateError::Filesystem)?;
    let mut serialized = Vec::new();
    file.read_to_end(&mut serialized)
        .map_err(|source| StateError::Io {
            action: "read",
            path: state_file.to_path_buf(),
            source,
        })?;
    let state: State = serde_json::from_slice(&serialized).map_err(StateError::Decode)?;
    state.validate_peer(
        expected_state_dir,
        expected_account_home,
        expected_machine_id,
    )?;
    Ok(state)
}

pub fn load(state_file: &Path, expected_state_dir: &Path) -> Result<State, StateError> {
    validate_canonical_equal(
        state_file
            .parent()
            .ok_or(StateError::Invalid("state file path has no parent"))?,
        expected_state_dir,
        "state parent directory",
    )?;
    validate_owned_regular_file(state_file)?;
    let (parent, file_name) = split_file(state_file)?;
    let handle = DirectoryHandle::open(parent)?;
    let mut file: File = handle
        .open_regular_file(file_name)
        .map_err(StateError::Filesystem)?;
    let mut serialized = Vec::new();
    file.read_to_end(&mut serialized)
        .map_err(|source| StateError::Io {
            action: "read",
            path: state_file.to_path_buf(),
            source,
        })?;
    parse(&serialized, expected_state_dir)
}

pub fn write(
    state_file: &Path,
    expected_state_dir: &Path,
    state: &State,
) -> Result<(), StateError> {
    validate_canonical_equal(
        state_file
            .parent()
            .ok_or(StateError::Invalid("state file path has no parent"))?,
        expected_state_dir,
        "state parent directory",
    )?;
    state.validate(expected_state_dir)?;
    let serialized = serde_json::to_vec_pretty(state).map_err(StateError::Encode)?;
    atomic_write(AtomicWrite::new(state_file, &serialized, 0o600))?;
    Ok(())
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

pub fn machine_id_is_safe(machine_id: &str) -> bool {
    let mut characters = machine_id.bytes();
    matches!(characters.next(), Some(first) if first.is_ascii_alphanumeric())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, b'.' | b'_' | b'-')
        })
}

pub fn fallback_machine_id() -> Option<String> {
    let hostname = std::fs::read_to_string("/etc/hostname").ok()?;
    fallback_machine_id_for(current_uid(), &hostname)
}

fn fallback_machine_id_for(uid: u32, hostname: &str) -> Option<String> {
    let hostname = hostname.trim();
    if hostname.is_empty() {
        return None;
    }
    let digest = format!("{:x}", Sha256::digest(hostname.as_bytes()));
    Some(format!("fallback-{uid}-{}", &digest[..16]))
}

fn validate_artifact(artifact: &Artifact) -> Result<(), StateError> {
    validate_owned_regular_file(&artifact.path)?;
    if artifact.owner_uid != current_uid() {
        return Err(StateError::Filesystem(SafeFsError::WrongOwner {
            path: artifact.path.clone(),
            expected: current_uid(),
            actual: artifact.owner_uid,
        }));
    }
    if artifact.sha256.len() != 64
        || !artifact
            .sha256
            .bytes()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Err(StateError::Invalid("artifact SHA-256 is malformed"));
    }
    let actual = sha256_file(&artifact.path)?;
    if actual != artifact.sha256 {
        return Err(StateError::HashMismatch {
            path: artifact.path.clone(),
            expected: artifact.sha256.clone(),
            actual,
        });
    }
    Ok(())
}

fn validate_managed_path(path: &Path, roots: &[PathBuf]) -> Result<(), StateError> {
    validate_absolute_path(path).map_err(StateError::Filesystem)?;
    let canonical = path.canonicalize().map_err(|source| StateError::Io {
        action: "canonicalize managed path",
        path: path.to_path_buf(),
        source,
    })?;
    if canonical != path || !roots.iter().any(|root| canonical.starts_with(root)) {
        return Err(StateError::OutsideManagedRoot {
            path: path.to_path_buf(),
        });
    }
    Ok(())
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

fn split_file(path: &Path) -> Result<(&Path, &Path), StateError> {
    let parent = path
        .parent()
        .ok_or(StateError::Invalid("state file path has no parent"))?;
    let name = path
        .file_name()
        .map(Path::new)
        .ok_or(StateError::Invalid("state file path has no file name"))?;
    Ok((parent, name))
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
        let direnv_path = pixi_home.join("bin/direnv");
        std::fs::create_dir_all(pixi_home.join("bin")).unwrap();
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
            release: Some(ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: env!("CARGO_PKG_VERSION").to_owned(),
            }),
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

        write(&state_file, &state.state_dir, &state).unwrap();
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
    fn fallback_machine_id_is_host_specific() {
        assert_ne!(
            fallback_machine_id_for(1000, "host-a"),
            fallback_machine_id_for(1000, "host-b")
        );
        assert_eq!(
            fallback_machine_id_for(1000, "  host-a\n"),
            fallback_machine_id_for(1000, "host-a")
        );
        assert!(fallback_machine_id_for(1000, "  ").is_none());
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
    fn loads_peer_nfs_state_whose_local_paths_do_not_exist_locally() {
        let context = TestContext::new();
        let account_home = context.home().to_path_buf();
        let peer_state_dir = context.root().join("shared/machines/peer-host");
        std::fs::create_dir_all(&peer_state_dir).unwrap();
        let peer_local = PathBuf::from("/nonexistent-peer-host-local-home");
        let peer_data = peer_local.join(".local/share/pixi-eden");
        let peer_config = peer_local.join(".local/config/pixi-eden");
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
            direnv: peer_artifact(peer_pixi.join("bin/direnv")),
            generation: 1,
            release: Some(ReleaseMetadata {
                shared_release_version: Some("0.10.0".to_owned()),
                local_payload_version: "0.10.0".to_owned(),
            }),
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
}
