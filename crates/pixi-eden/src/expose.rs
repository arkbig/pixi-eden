use crate::{ExposeArgs, runtime::state_from_environment};
use eden_core::atomic::{AtomicWrite, atomic_write, remove_verified_regular};
use eden_core::safe_fs::{
    validate_absolute_path, validate_owned_directory, validate_owned_regular_file,
};
use eden_core::state::{State, sha256_file};
use eden_core::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

const RECORD_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExposureRecord {
    record_version: u32,
    destination: PathBuf,
    exposure_type: String,
    target: PathBuf,
    target_sha256: String,
    machine_id: String,
    generation: u64,
    environment: String,
    command: String,
}

#[derive(Debug, Deserialize)]
struct PixiGlobalEnvironment {
    name: String,
    #[serde(default)]
    exposed: Vec<PixiGlobalExposure>,
}

#[derive(Debug, Deserialize)]
struct PixiGlobalExposure {
    exposed_name: String,
    executable: String,
}

pub fn expose(args: &ExposeArgs) -> AppResult<String> {
    if args.docker {
        return Err(AppError::not_implemented("Docker CLI plugin exposure"));
    }
    let destination = args
        .to
        .as_deref()
        .ok_or_else(|| AppError::usage("--to is required for generic exposure"))?;
    if args.package.is_some() {
        return Err(AppError::usage("--package is a Docker plugin option"));
    }
    let state = state_from_environment()?;
    let resolved = resolve_global_executable(&state, &args.command, args.environment.as_deref())?;
    expose_symlink(
        &state,
        &args.command,
        &resolved.environment,
        destination,
        &resolved.target,
    )
}

pub fn unexpose(path: &Path) -> AppResult<String> {
    let state = state_from_environment()?;
    unexpose_with_state(path, &state)
}

fn unexpose_with_state(path: &Path, state: &State) -> AppResult<String> {
    let record_path = record_path(path)?;
    let record = load_record(&record_path)?;
    if record.record_version != RECORD_VERSION
        || record.destination != path
        || record.exposure_type != "symlink"
        || record.machine_id != state.machine_id
        || record.generation != state.generation
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "exposure record does not match the current runtime: {}",
                path.display()
            ),
        ));
    }
    validate_owned_regular_file(&record.target).map_err(AppError::from)?;
    let current_target_hash = sha256_file(&record.target).map_err(AppError::from)?;
    if current_target_hash != record.target_sha256 {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "exposure target changed; refusing to remove: {}",
                path.display()
            ),
        ));
    }
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not inspect exposure {}: {error}", path.display()),
        )
    })?;
    if !metadata.file_type().is_symlink() {
        return Err(AppError::new(
            ErrorKind::User,
            format!("exposure is not a symlink: {}", path.display()),
        ));
    }
    let actual_target = fs::read_link(path).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not read exposure target {}: {error}", path.display()),
        )
    })?;
    if actual_target != record.target {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "symlink target changed; refusing to remove: {}",
                path.display()
            ),
        ));
    }
    fs::remove_file(path).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not remove exposure {}: {error}", path.display()),
        )
    })?;
    let record_hash = sha256_file(&record_path).map_err(AppError::from)?;
    remove_verified_regular(&record_path, &record_hash).map_err(AppError::from)?;
    Ok(format!("Removed exposure {}", path.display()))
}

struct ResolvedExecutable {
    environment: String,
    target: PathBuf,
}

fn resolve_global_executable(
    state: &State,
    command: &str,
    requested_environment: Option<&str>,
) -> AppResult<ResolvedExecutable> {
    if command.is_empty() || !command.bytes().all(safe_command_byte) {
        return Err(AppError::usage(format!(
            "unsafe exposure command: {command}"
        )));
    }
    let output = Command::new(&state.pixi.path)
        .args(["global", "list", "--json"])
        .env("PIXI_HOME", &state.pixi_home)
        .output()
        .map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not inspect Pixi Global commands: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(AppError::external("pixi global list --json", output.status));
    }
    let environments: Vec<PixiGlobalEnvironment> =
        serde_json::from_slice(&output.stdout).map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not decode Pixi Global metadata: {error}"),
            )
        })?;
    let mut matches = Vec::new();
    for environment in environments {
        if requested_environment.is_some_and(|requested| requested != environment.name) {
            continue;
        }
        for exposed in environment.exposed {
            if exposed.exposed_name == command {
                let target = state.pixi_home.join("bin").join(exposed.executable);
                matches.push((environment.name.clone(), target));
            }
        }
    }
    if matches.len() != 1 {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "Pixi Global command {command:?} matched {} environments; specify --environment",
                matches.len()
            ),
        ));
    }
    let (environment, target) = matches.remove(0);
    validate_owned_regular_file(&target).map_err(AppError::from)?;
    Ok(ResolvedExecutable {
        environment,
        target,
    })
}

fn expose_symlink(
    state: &State,
    command: &str,
    environment: &str,
    destination: &Path,
    target: &Path,
) -> AppResult<String> {
    validate_absolute_path(destination).map_err(AppError::from)?;
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::usage("exposure destination must have a parent"))?;
    validate_owned_directory(parent).map_err(AppError::from)?;
    if destination.exists() || fs::symlink_metadata(destination).is_ok() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "exposure destination already exists: {}",
                destination.display()
            ),
        ));
    }
    let record_path = record_path(destination)?;
    if record_path.exists() || fs::symlink_metadata(&record_path).is_ok() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "exposure ownership record already exists: {}",
                record_path.display()
            ),
        ));
    }
    let target_hash = sha256_file(target).map_err(AppError::from)?;
    let record = ExposureRecord {
        record_version: RECORD_VERSION,
        destination: destination.to_path_buf(),
        exposure_type: "symlink".to_owned(),
        target: target.to_path_buf(),
        target_sha256: target_hash,
        machine_id: state.machine_id.clone(),
        generation: state.generation,
        environment: environment.to_owned(),
        command: command.to_owned(),
    };
    let serialized = serde_json::to_vec_pretty(&record).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode exposure record: {error}"),
        )
    })?;
    symlink(target, destination).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not create exposure {}: {error}",
                destination.display()
            ),
        )
    })?;
    if let Err(error) = atomic_write(AtomicWrite::new(&record_path, &serialized, 0o600)) {
        let cleanup = fs::remove_file(destination);
        if let Err(cleanup) = cleanup {
            return Err(AppError::new(
                ErrorKind::System,
                format!(
                    "{error}; could not roll back exposure {}: {cleanup}",
                    destination.display()
                ),
            ));
        }
        return Err(AppError::from(error));
    }
    Ok(format!("Exposed {command} at {}", destination.display()))
}

fn record_path(destination: &Path) -> AppResult<PathBuf> {
    validate_absolute_path(destination).map_err(AppError::from)?;
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::usage("exposure destination must have a parent"))?;
    let name = destination
        .file_name()
        .ok_or_else(|| AppError::usage("exposure destination must have a file name"))?;
    Ok(parent.join(format!(".{}.pixi-eden-exposure", name.to_string_lossy())))
}

fn load_record(path: &Path) -> AppResult<ExposureRecord> {
    validate_owned_regular_file(path).map_err(AppError::from)?;
    let serialized = fs::read(path).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read exposure record {}: {error}", path.display()),
        )
    })?;
    serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid exposure record {}: {error}", path.display()),
        )
    })
}

fn safe_command_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_core::safe_fs::{current_uid, ensure_owned_directory};
    use eden_core::state::{Artifact, HomeMode, ReleaseMetadata, STATE_VERSION};
    use eden_test_support::TestContext;
    use std::os::unix::fs::PermissionsExt;

    fn state(context: &TestContext) -> State {
        let data = context.root().join("data/pixi-eden");
        let config = context.root().join("config/pixi-eden");
        let state_dir = context.root().join("state/pixi-eden");
        let pixi_home = data.join("pixi");
        for path in [
            data.join("bin"),
            config.clone(),
            state_dir.clone(),
            pixi_home.join("bin"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let binary = data.join("bin/pixi-eden");
        let runtime = config.join("runtime.json");
        let pixi = pixi_home.join("bin/pixi");
        let direnv = pixi_home.join("bin/direnv");
        let tool = pixi_home.join("bin/docker-buildx");
        for path in [&binary, &runtime, &pixi, &direnv, &tool] {
            std::fs::write(path, b"executable").unwrap();
        }
        let mut permissions = std::fs::metadata(&tool).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&tool, permissions).unwrap();
        let artifact = |path: &Path| Artifact {
            path: path.to_path_buf(),
            sha256: sha256_file(path).unwrap(),
            owner_uid: current_uid(),
        };
        State {
            state_version: STATE_VERSION,
            machine_id: "test-machine".to_owned(),
            home_mode: HomeMode::Local,
            account_home: context.home().to_path_buf(),
            local_home: context.home().to_path_buf(),
            data_dir: data.clone(),
            config_dir: config.clone(),
            state_dir,
            pixi_home,
            binary: artifact(&binary),
            runtime_artifact: artifact(&runtime),
            pixi: artifact(&pixi),
            direnv: artifact(&direnv),
            generation: 1,
            release: Some(ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: "0.10.0".to_owned(),
            }),
            managed_roots: vec![data, config],
        }
    }

    #[test]
    fn generic_exposure_and_unexpose_preserve_ownership() {
        let context = TestContext::new();
        let state = state(&context);
        let destination = context.root().join("dest/tool");
        ensure_owned_directory(destination.parent().unwrap()).unwrap();
        let target = state.pixi_home.join("bin/docker-buildx");

        expose_symlink(&state, "docker-buildx", "build-env", &destination, &target).unwrap();

        assert_eq!(fs::read_link(&destination).unwrap(), target);
        let record_path = record_path(&destination).unwrap();
        let record = load_record(&record_path).unwrap();
        assert_eq!(record.command, "docker-buildx");
        assert_eq!(record.target_sha256, sha256_file(&record.target).unwrap());
        unexpose_with_state(&destination, &state).unwrap();
        assert!(!destination.exists());
        assert!(!record_path.exists());
    }

    #[test]
    fn refuses_existing_destination_and_changed_symlink() {
        let context = TestContext::new();
        let state = state(&context);
        let destination = context.root().join("dest/tool");
        ensure_owned_directory(destination.parent().unwrap()).unwrap();
        std::fs::write(&destination, b"user data").unwrap();

        assert!(
            expose_symlink(
                &state,
                "tool",
                "env",
                &destination,
                &state.pixi_home.join("bin/docker-buildx")
            )
            .is_err()
        );
        assert_eq!(std::fs::read(destination).unwrap(), b"user data");
    }

    #[test]
    fn unexpose_preserves_a_changed_symlink() {
        let context = TestContext::new();
        let state = state(&context);
        let destination = context.root().join("dest/changed-tool");
        ensure_owned_directory(destination.parent().unwrap()).unwrap();
        let target = state.pixi_home.join("bin/docker-buildx");
        expose_symlink(&state, "docker-buildx", "build-env", &destination, &target).unwrap();
        fs::remove_file(&destination).unwrap();
        let different = context.write_fixture("different-tool", "different");
        symlink(&different, &destination).unwrap();

        assert!(unexpose_with_state(&destination, &state).is_err());

        assert_eq!(fs::read_link(&destination).unwrap(), different);
        assert!(record_path(&destination).unwrap().exists());
    }

    #[test]
    fn resolves_verified_global_command_from_pixi_metadata() {
        let context = TestContext::new();
        let state = state(&context);
        std::fs::write(
            &state.pixi.path,
            b"#!/bin/sh\nprintf '%s\\n' '[{\"name\":\"build-env\",\"exposed\":[{\"exposed_name\":\"docker-buildx\",\"executable\":\"docker-buildx\"}]}]'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&state.pixi.path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&state.pixi.path, permissions).unwrap();

        let resolved =
            resolve_global_executable(&state, "docker-buildx", Some("build-env")).unwrap();

        assert_eq!(resolved.environment, "build-env");
        assert_eq!(resolved.target, state.pixi_home.join("bin/docker-buildx"));
    }
}
