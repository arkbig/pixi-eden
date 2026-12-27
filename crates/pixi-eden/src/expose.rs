use crate::{ExposeArgs, runtime::state_from_environment};
use eden_core::atomic::{AtomicWrite, atomic_write, remove_verified_regular};
use eden_core::lease::{LeaseKind, LeaseRegistry};
use eden_core::safe_fs::{
    ensure_owned_directory, validate_absolute_path, validate_owned_directory,
    validate_owned_regular_file,
};
use eden_core::state::{State, sha256_file};
use eden_core::{AppError, AppResult, ErrorKind, child_exit_code};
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
    #[serde(default)]
    launcher: Option<PathBuf>,
    #[serde(default)]
    launcher_sha256: Option<String>,
    #[serde(default)]
    package: Option<String>,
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
    #[serde(default)]
    dependencies: Vec<PixiGlobalDependency>,
}

#[derive(Debug, Deserialize)]
struct PixiGlobalExposure {
    exposed_name: String,
    executable: String,
}

#[derive(Debug, Deserialize)]
struct PixiGlobalDependency {
    name: String,
    version: String,
}

pub fn expose(args: &ExposeArgs) -> AppResult<String> {
    let state = state_from_environment()?;
    with_management_lease(&state, || expose_with_state(args, &state))
}

fn expose_with_state(args: &ExposeArgs, state: &State) -> AppResult<String> {
    if args.docker {
        return expose_docker(args, state);
    }
    let destination = args
        .to
        .as_deref()
        .ok_or_else(|| AppError::usage("--to is required for generic exposure"))?;
    if args.package.is_some() {
        return Err(AppError::usage("--package is a Docker plugin option"));
    }
    let resolved = resolve_global_executable(state, &args.command, args.environment.as_deref())?;
    expose_symlink(
        state,
        &args.command,
        &resolved.environment,
        destination,
        &resolved.target,
    )
}

pub fn unexpose(path: &Path) -> AppResult<String> {
    let state = state_from_environment()?;
    with_management_lease(&state, || unexpose_with_state(path, &state))
}

fn unexpose_with_state(path: &Path, state: &State) -> AppResult<String> {
    let record_path = record_path(path)?;
    let record = load_record(&record_path)?;
    if record.record_version != RECORD_VERSION
        || record.destination != path
        || !matches!(record.exposure_type.as_str(), "symlink" | "docker-plugin")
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
    let remove_link = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let actual_target = fs::read_link(path).map_err(|error| {
                AppError::new(
                    ErrorKind::User,
                    format!("could not read exposure target {}: {error}", path.display()),
                )
            })?;
            let expected_launcher = record.launcher.as_ref().unwrap_or(&record.target);
            if actual_target != *expected_launcher {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "symlink target changed; refusing to remove: {}",
                        path.display()
                    ),
                ));
            }
            true
        }
        Ok(_) => {
            return Err(AppError::new(
                ErrorKind::User,
                format!("exposure is not a symlink: {}", path.display()),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(AppError::new(
                ErrorKind::User,
                format!("could not inspect exposure {}: {error}", path.display()),
            ));
        }
    };
    if let Some(launcher) = &record.launcher {
        let launcher_hash = record.launcher_sha256.as_deref().ok_or_else(|| {
            AppError::new(
                ErrorKind::User,
                "Docker plugin record is missing its launcher hash",
            )
        })?;
        if sha256_file(launcher).map_err(AppError::from)? != launcher_hash {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "plugin launcher changed; refusing to remove: {}",
                    launcher.display()
                ),
            ));
        }
    }
    if remove_link {
        fs::remove_file(path).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not remove exposure {}: {error}", path.display()),
            )
        })?;
    }
    let record_hash = sha256_file(&record_path).map_err(AppError::from)?;
    remove_verified_regular(&record_path, &record_hash).map_err(AppError::from)?;
    Ok(format!("Removed exposure {}", path.display()))
}

fn expose_docker(args: &ExposeArgs, state: &State) -> AppResult<String> {
    let environment = args
        .environment
        .clone()
        .unwrap_or_else(|| args.command.clone());
    let package = args.package.clone().unwrap_or_else(|| environment.clone());
    let resolved = resolve_global_executable(state, &args.command, Some(&environment))?;
    resolve_package_version(state, &environment, &package)?;
    let destination = docker_destination(args.to.as_deref(), &args.command, &state.account_home)?;
    expose_plugin_symlink(
        state,
        &args.command,
        &environment,
        &package,
        &destination,
        &resolved.target,
    )
}

fn with_management_lease<T>(
    state: &State,
    operation: impl FnOnce() -> AppResult<T>,
) -> AppResult<T> {
    let lease_dir =
        ensure_owned_directory(&state.state_dir.join("leases")).map_err(AppError::from)?;
    let registry = LeaseRegistry::new(lease_dir, &state.machine_id, state.generation)
        .map_err(AppError::from)?;
    let lease = registry
        .acquire(LeaseKind::Management)
        .map_err(AppError::from)?;
    match (operation(), lease.release()) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(original), Ok(())) => Err(original),
        (Ok(_), Err(release)) => Err(AppError::new(
            ErrorKind::System,
            format!("exposure publication completed but lease release failed: {release}"),
        )),
        (Err(original), Err(release)) => Err(AppError::new(
            original.kind(),
            format!("{original}; exposure lease release also failed: {release}"),
        )),
    }
}

fn docker_destination(
    explicit: Option<&Path>,
    command: &str,
    account_home: &Path,
) -> AppResult<PathBuf> {
    if let Some(path) = explicit {
        validate_absolute_path(path).map_err(AppError::from)?;
        return Ok(path.to_path_buf());
    }
    let config = match std::env::var_os("DOCKER_CONFIG") {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                std::env::current_dir()
                    .map_err(|error| {
                        AppError::new(
                            ErrorKind::System,
                            format!("could not resolve relative DOCKER_CONFIG: {error}"),
                        )
                    })?
                    .join(path)
            }
        }
        _ => account_home.join(".docker"),
    };
    Ok(config.join("cli-plugins").join(command))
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

fn resolve_package_version(state: &State, environment: &str, package: &str) -> AppResult<String> {
    let output = Command::new(&state.pixi.path)
        .args(["global", "list", "--json"])
        .env("PIXI_HOME", &state.pixi_home)
        .output()
        .map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not inspect Pixi Global metadata: {error}"),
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
    let versions: Vec<_> = environments
        .into_iter()
        .filter(|candidate| candidate.name == environment)
        .flat_map(|candidate| candidate.dependencies)
        .filter(|dependency| dependency.name == package)
        .map(|dependency| dependency.version)
        .collect();
    if versions.len() != 1 {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "Pixi package {package:?} matched {} versions in environment {environment:?}",
                versions.len()
            ),
        ));
    }
    Ok(versions.into_iter().next().unwrap())
}

fn expose_symlink(
    state: &State,
    command: &str,
    environment: &str,
    destination: &Path,
    target: &Path,
) -> AppResult<String> {
    validate_destination_mode(state, destination)?;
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
        launcher: None,
        launcher_sha256: None,
        package: None,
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

fn expose_plugin_symlink(
    state: &State,
    command: &str,
    environment: &str,
    package: &str,
    destination: &Path,
    target: &Path,
) -> AppResult<String> {
    validate_destination_mode(state, destination)?;
    validate_absolute_path(destination).map_err(AppError::from)?;
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::usage("Docker plugin destination must have a parent"))?;
    if !parent.exists() {
        eden_core::safe_fs::ensure_owned_directory(parent).map_err(AppError::from)?;
    }

    validate_owned_directory(parent).map_err(AppError::from)?;
    if destination.exists() || fs::symlink_metadata(destination).is_ok() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "Docker plugin destination already exists: {}",
                destination.display()
            ),
        ));
    }

    let record_path = record_path(destination)?;
    if record_path.exists() || fs::symlink_metadata(&record_path).is_ok() {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "Docker plugin ownership record already exists: {}",
                record_path.display()
            ),
        ));
    }
    let record = ExposureRecord {
        record_version: RECORD_VERSION,
        destination: destination.to_path_buf(),
        exposure_type: "docker-plugin".to_owned(),
        target: target.to_path_buf(),
        target_sha256: sha256_file(target).map_err(AppError::from)?,
        launcher: Some(state.binary.path.clone()),
        launcher_sha256: Some(sha256_file(&state.binary.path).map_err(AppError::from)?),
        package: Some(package.to_owned()),
        machine_id: state.machine_id.clone(),
        generation: state.generation,
        environment: environment.to_owned(),
        command: command.to_owned(),
    };
    let serialized = serde_json::to_vec_pretty(&record).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode Docker plugin record: {error}"),
        )
    })?;
    symlink(&state.binary.path, destination).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!(
                "could not create Docker plugin {}: {error}",
                destination.display()
            ),
        )
    })?;
    if let Err(error) = atomic_write(AtomicWrite::new(&record_path, &serialized, 0o600)) {
        if let Err(cleanup) = fs::remove_file(destination) {
            return Err(AppError::new(
                ErrorKind::System,
                format!(
                    "{error}; could not roll back Docker plugin {}: {cleanup}",
                    destination.display()
                ),
            ));
        }
        return Err(AppError::from(error));
    }
    Ok(format!(
        "Exposed Docker plugin {command} at {}",
        destination.display()
    ))
}

fn validate_destination_mode(state: &State, destination: &Path) -> AppResult {
    if state.home_mode != eden_core::state::HomeMode::Nfs {
        return Ok(());
    }
    if destination.starts_with(&state.account_home) {
        return Err(nfs_destination_rejected(state, destination, "account home"));
    }
    let mut ancestor = destination.parent();
    while let Some(candidate) = ancestor {
        if candidate.exists() {
            let canonical = candidate.canonicalize().map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not canonicalize {}: {error}", candidate.display()),
                )
            })?;
            if canonical.starts_with(&state.account_home) {
                return Err(nfs_destination_rejected(state, destination, "account home"));
            }
            if matches!(
                eden_core::safe_fs::filesystem_kind(&canonical),
                Ok(eden_core::safe_fs::FilesystemKind::Nfs)
            ) {
                return Err(nfs_destination_rejected(
                    state,
                    destination,
                    "a shared NFS filesystem",
                ));
            }
            break;
        }
        ancestor = candidate.parent();
    }
    Ok(())
}

fn nfs_destination_rejected(state: &State, destination: &Path, location: &str) -> AppError {
    AppError::new(
        ErrorKind::User,
        format!(
            "NFS exposure destinations must be host-local; {} is on {location}. Use a host-local path under {}",
            destination.display(),
            state.local_home.display()
        ),
    )
}

pub fn try_dispatch_invocation() -> Option<i32> {
    let invocation = std::env::args_os().next()?;
    let invocation = Path::new(&invocation);
    if invocation.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        !name.starts_with("docker-")
    }) {
        return None;
    }
    if invocation
        .file_name()
        .is_none_or(|name| name == "pixi-eden")
    {
        return None;
    }
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let invocation = if invocation.is_absolute() {
        invocation.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(invocation)
    };
    match dispatch_plugin(&invocation, &arguments) {
        Ok(code) => Some(code),
        Err(error) => {
            eprintln!("[pixi-eden] ERROR {error}");
            Some(error.exit_code())
        }
    }
}

fn dispatch_plugin(destination: &Path, arguments: &[std::ffi::OsString]) -> AppResult<i32> {
    let state = state_from_environment()?;
    dispatch_plugin_with_state(destination, arguments, &state)
}

fn dispatch_plugin_with_state(
    destination: &Path,
    arguments: &[std::ffi::OsString],
    state: &State,
) -> AppResult<i32> {
    let record_path = record_path(destination)?;
    let record = load_record(&record_path)?;
    if record.exposure_type != "docker-plugin"
        || record.destination != destination
        || record.machine_id != state.machine_id
        || record.generation != state.generation
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "Docker plugin ownership record is invalid for {}",
                destination.display()
            ),
        ));
    }
    let actual_launcher = fs::read_link(destination).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not verify Docker plugin symlink: {error}"),
        )
    })?;
    if record.launcher.as_deref() != Some(actual_launcher.as_path()) {
        return Err(AppError::new(
            ErrorKind::User,
            "Docker plugin symlink changed; refusing to dispatch",
        ));
    }
    let actual_launcher_hash = sha256_file(&actual_launcher).map_err(AppError::from)?;
    if record.launcher_sha256.as_deref() != Some(actual_launcher_hash.as_str()) {
        return Err(AppError::new(
            ErrorKind::User,
            "Docker plugin launcher changed; refusing to dispatch",
        ));
    }
    if sha256_file(&record.target).map_err(AppError::from)? != record.target_sha256 {
        return Err(AppError::new(
            ErrorKind::User,
            "Docker plugin target changed; refusing to dispatch",
        ));
    }
    let package = record.package.as_deref().ok_or_else(|| {
        AppError::new(
            ErrorKind::User,
            "Docker plugin record is missing its package",
        )
    })?;
    let version = resolve_package_version(state, &record.environment, package)?;
    let plugin_arguments = docker_plugin_arguments(&record.command, arguments);
    if plugin_arguments
        .first()
        .is_some_and(|argument| argument == "docker-cli-plugin-metadata")
    {
        return plugin_metadata(&record, plugin_arguments, &version);
    }
    if is_version_query(&record.command, plugin_arguments) {
        return print_plugin_version(&record.command, plugin_arguments, &version);
    }
    let status = Command::new(&record.target)
        .args(arguments)
        .env("PIXI_HOME", &state.pixi_home)
        .status()
        .map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not execute Docker plugin: {error}"),
            )
        })?;
    Ok(child_exit_code(status))
}

fn docker_plugin_arguments<'a>(
    command: &str,
    arguments: &'a [std::ffi::OsString],
) -> &'a [std::ffi::OsString] {
    let mut offset = 0;
    while offset < arguments.len() {
        match arguments[offset].to_string_lossy().as_ref() {
            "--config" => offset += 2,
            "--debug" => offset += 1,
            _ => break,
        }
    }
    let plugin = command.strip_prefix("docker-").unwrap_or(command);
    if arguments
        .get(offset)
        .is_some_and(|argument| argument == plugin)
    {
        offset += 1;
    }
    &arguments[offset.min(arguments.len())..]
}

fn plugin_metadata(
    record: &ExposureRecord,
    arguments: &[std::ffi::OsString],
    version: &str,
) -> AppResult<i32> {
    let text = plugin_metadata_text(record, arguments, version)?;
    println!("{text}");
    Ok(0)
}

fn plugin_metadata_text(
    record: &ExposureRecord,
    arguments: &[std::ffi::OsString],
    version: &str,
) -> AppResult<String> {
    let output = Command::new(&record.target)
        .args(arguments)
        .output()
        .map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not query Docker plugin metadata: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(AppError::external(
            "Docker plugin metadata query",
            output.status,
        ));
    }
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|error| {
            AppError::new(
                ErrorKind::External,
                format!("could not decode Docker plugin metadata: {error}"),
            )
        })?;
    let object = metadata.as_object_mut().ok_or_else(|| {
        AppError::new(
            ErrorKind::External,
            "Docker plugin metadata is not a JSON object",
        )
    })?;
    object.insert(
        "Version".to_owned(),
        serde_json::Value::String(format!("v{version}")),
    );
    serde_json::to_string(object).map_err(|error| {
        AppError::new(
            ErrorKind::External,
            format!("could not encode Docker plugin metadata: {error}"),
        )
    })
}

fn is_version_query(command: &str, arguments: &[std::ffi::OsString]) -> bool {
    let _ = command;
    if !arguments
        .first()
        .is_some_and(|argument| argument == "version")
    {
        return false;
    }
    arguments.iter().skip(1).all(|argument| {
        matches!(
            argument.to_string_lossy().as_ref(),
            "--short" | "--format=json" | "--format" | "json"
        )
    })
}

fn print_plugin_version(
    command: &str,
    arguments: &[std::ffi::OsString],
    version: &str,
) -> AppResult<i32> {
    let text = plugin_version_text(command, arguments, version);
    println!("{text}");
    Ok(0)
}

fn plugin_version_text(command: &str, arguments: &[std::ffi::OsString], version: &str) -> String {
    if command == "docker-compose" {
        if arguments.iter().any(|argument| argument == "--format=json")
            || arguments
                .windows(2)
                .any(|pair| pair[0] == "--format" && pair[1] == "json")
        {
            format!("{{\"version\":\"v{version}\"}}")
        } else if arguments.iter().any(|argument| argument == "--short") {
            version.to_owned()
        } else {
            format!("Docker Compose version v{version}")
        }
    } else if command == "docker-buildx" {
        format!("github.com/docker/buildx v{version}")
    } else {
        version.to_owned()
    }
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
            context.home().join(".local/bin"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let binary = data.join("bin/pixi-eden");
        let runtime = config.join("runtime.json");
        let pixi = pixi_home.join("bin/pixi");
        let direnv = pixi_home.join("bin/direnv");
        let tool = pixi_home.join("bin/docker-buildx");
        let launcher = context.home().join(".local/bin/pixi-eden");
        for path in [&binary, &launcher, &runtime, &pixi, &direnv, &tool] {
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
            launcher: artifact(&launcher),
            runtime_artifact: artifact(&runtime),
            pixi: artifact(&pixi),
            direnv: artifact(&direnv),
            generation: 1,
            release: Some(ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: "0.10.0".to_owned(),
            }),
            managed_roots: vec![data, config, context.home().join(".local/bin")],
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
    fn unexpose_can_resume_after_symlink_removal() {
        let context = TestContext::new();
        let state = state(&context);
        let destination = context.root().join("dest/retry-tool");
        ensure_owned_directory(destination.parent().unwrap()).unwrap();
        expose_symlink(
            &state,
            "docker-buildx",
            "build-env",
            &destination,
            &state.pixi_home.join("bin/docker-buildx"),
        )
        .unwrap();
        let record_path = record_path(&destination).unwrap();
        fs::remove_file(&destination).unwrap();

        unexpose_with_state(&destination, &state).unwrap();

        assert!(!record_path.exists());
    }

    #[test]
    fn unexpose_holds_a_management_lease() {
        let context = TestContext::new();
        let state = state(&context);
        let destination = context.root().join("dest/leased-tool");
        ensure_owned_directory(destination.parent().unwrap()).unwrap();
        expose_symlink(
            &state,
            "docker-buildx",
            "build-env",
            &destination,
            &state.pixi_home.join("bin/docker-buildx"),
        )
        .unwrap();

        with_management_lease(&state, || {
            let registry = LeaseRegistry::new(
                state.state_dir.join("leases"),
                &state.machine_id,
                state.generation,
            )
            .unwrap();
            assert_eq!(registry.list().unwrap()[0].kind, LeaseKind::Management);
            unexpose_with_state(&destination, &state)
        })
        .unwrap();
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

    #[test]
    fn docker_plugin_rewrites_metadata_version_and_delegates_normally() {
        let context = TestContext::new();
        let state = state(&context);
        std::fs::write(
            &state.pixi.path,
            b"#!/bin/sh\nprintf '%s\\n' '[{\"name\":\"build-env\",\"dependencies\":[{\"name\":\"build-pkg\",\"version\":\"1.2.3\"}],\"exposed\":[{\"exposed_name\":\"docker-buildx\",\"executable\":\"docker-buildx\"}]}]'\n",
        )
        .unwrap();
        let target = state.pixi_home.join("bin/docker-buildx");
        let delegated = context.root().join("delegated");
        std::fs::write(
            &target,
            format!(
                "#!/bin/sh\nif [ \"${{1:-}}\" = docker-cli-plugin-metadata ]; then\n  printf '%s\\n' '{{\"SchemaVersion\":\"0.1.0\",\"Vendor\":\"Test\",\"Version\":\"\"}}'\nelse\n  printf '%s\\n' \"$*\" > '{}'\nfi\n",
                delegated.display()
            ),
        )
        .unwrap();
        for path in [&state.pixi.path, &target] {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).unwrap();
        }
        let destination = context.root().join("docker/cli-plugins/docker-buildx");
        ensure_owned_directory(destination.parent().unwrap()).unwrap();
        expose_plugin_symlink(
            &state,
            "docker-buildx",
            "build-env",
            "build-pkg",
            &destination,
            &target,
        )
        .unwrap();
        let record = load_record(&record_path(&destination).unwrap()).unwrap();

        let metadata = plugin_metadata_text(
            &record,
            &[std::ffi::OsString::from("docker-cli-plugin-metadata")],
            "1.2.3",
        )
        .unwrap();
        let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(metadata["Version"], "v1.2.3");
        assert_eq!(
            plugin_version_text(
                "docker-buildx",
                &[
                    std::ffi::OsString::from("buildx"),
                    std::ffi::OsString::from("version"),
                ],
                "1.2.3",
            ),
            "github.com/docker/buildx v1.2.3"
        );
        assert_eq!(
            plugin_version_text(
                "docker-compose",
                &[
                    std::ffi::OsString::from("compose"),
                    std::ffi::OsString::from("version"),
                    std::ffi::OsString::from("--short"),
                ],
                "2.30.0",
            ),
            "2.30.0"
        );
        assert_eq!(
            dispatch_plugin_with_state(
                &destination,
                &[
                    std::ffi::OsString::from("buildx"),
                    std::ffi::OsString::from("build"),
                    std::ffi::OsString::from("--tag"),
                    std::ffi::OsString::from("two words"),
                ],
                &state,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            std::fs::read_to_string(delegated).unwrap(),
            "buildx build --tag two words\n"
        );
        assert!(!is_version_query(
            "docker-compose",
            &[
                std::ffi::OsString::from("compose"),
                std::ffi::OsString::from("run"),
                std::ffi::OsString::from("service"),
                std::ffi::OsString::from("version"),
            ]
        ));
        let docker_arguments = [
            std::ffi::OsString::from("--config"),
            std::ffi::OsString::from("/tmp/docker"),
            std::ffi::OsString::from("buildx"),
            std::ffi::OsString::from("version"),
        ];
        let normalized = docker_plugin_arguments("docker-buildx", &docker_arguments);
        assert_eq!(normalized[0], "version");

        let launcher = record.launcher.as_ref().unwrap();
        fs::write(launcher, b"modified launcher").unwrap();
        assert!(unexpose_with_state(&destination, &state).is_err());
        assert_eq!(fs::read_link(&destination).unwrap(), launcher.clone());
    }

    #[test]
    fn exposure_publication_holds_a_management_lease() {
        let context = TestContext::new();
        let state = state(&context);

        with_management_lease(&state, || {
            let registry = LeaseRegistry::new(
                state.state_dir.join("leases"),
                state.machine_id.clone(),
                state.generation,
            )
            .unwrap();
            assert_eq!(registry.list().unwrap().len(), 1);
            Ok(())
        })
        .unwrap();

        let registry = LeaseRegistry::new(
            state.state_dir.join("leases"),
            state.machine_id.clone(),
            state.generation,
        )
        .unwrap();
        assert!(registry.list().unwrap().is_empty());
    }

    #[test]
    fn nfs_mode_rejects_shared_account_and_symlinked_destinations_without_modifying_existing_files()
    {
        let context = TestContext::new();
        let mut state_a = state(&context);
        let local_a = context.root().join("host-a-local");
        let local_b = context.root().join("host-b-local");
        std::fs::create_dir(&local_a).unwrap();
        std::fs::create_dir(&local_b).unwrap();
        state_a.home_mode = HomeMode::Nfs;
        state_a.local_home = local_a.clone();
        let mut state_b = state_a.clone();
        state_b.machine_id = "host-b".to_owned();
        state_b.local_home = local_b.clone();

        let shared_dest = state_a.account_home.join(".local/bin/exposed-tool");
        std::fs::write(&shared_dest, b"keep-existing").unwrap();
        let err_a = expose_symlink(
            &state_a,
            "docker-buildx",
            "build-env",
            &shared_dest,
            &state_a.pixi_home.join("bin/docker-buildx"),
        )
        .unwrap_err();
        let err_b = expose_symlink(
            &state_b,
            "docker-buildx",
            "build-env",
            &shared_dest,
            &state_b.pixi_home.join("bin/docker-buildx"),
        )
        .unwrap_err();

        assert!(err_a.to_string().contains("must be host-local"));
        assert!(err_a.to_string().contains(&local_a.display().to_string()));
        assert!(err_b.to_string().contains("must be host-local"));
        assert!(err_b.to_string().contains(&local_b.display().to_string()));
        assert_eq!(std::fs::read(&shared_dest).unwrap(), b"keep-existing");

        let docker_shared =
            docker_destination(None, "docker-buildx", &state_a.account_home).unwrap();
        let docker_err = validate_destination_mode(&state_a, &docker_shared).unwrap_err();
        assert!(docker_err.to_string().contains("must be host-local"));

        let link_to_account = local_a.join("shared-alias");
        symlink(&state_a.account_home, &link_to_account).unwrap();
        let alias_err =
            validate_destination_mode(&state_a, &link_to_account.join("tool")).unwrap_err();
        assert!(alias_err.to_string().contains("must be host-local"));
    }
}
