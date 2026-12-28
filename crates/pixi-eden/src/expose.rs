use crate::ExposeArgs;
use crate::paths::discover;
use crate::pixi_global;
use crate::runtime::lease_registry;
use crate::transaction::to_json;
use eden_core::atomic::{AtomicWrite, atomic_write, remove_verified_regular};
use eden_core::lease::LeaseKind;
use eden_core::safe_fs::{
    FilesystemKind, ensure_owned_directory, filesystem_kind, path_is_occupied, read_owned_file,
    validate_absolute_path, validate_owned_directory, validate_owned_regular_file,
};
use eden_core::state::{HomeMode, State, sha256_bytes, sha256_file};
use eden_core::{AppError, AppResult, ErrorKind, finish_with};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

const RECORD_VERSION: u32 = 1;
pub const DOCKER_PREFIX: &str = "docker-";

/// Proves that PixiEden made the link beside it and says what the link stands for.
///
/// It identifies the machine but not the generation, so an update keeps exposures valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExposureRecord {
    record_version: u32,
    machine_id: String,
    /// The link, named through its canonical directory.
    destination: PathBuf,
    /// The path that the link contains.
    link: PathBuf,
    pub environment: String,
    pub command: String,
    pub target: PathBuf,
    target_sha256: String,
    /// The package that provides the version of a Docker CLI plugin.
    pub docker_package: Option<String>,
}

pub fn expose(args: &ExposeArgs) -> AppResult<String> {
    let state = discover()?.load()?;
    with_management_lease(&state, || expose_from(args, &state))
}

pub fn unexpose(path: &Path) -> AppResult<String> {
    let state = discover()?.load()?;
    with_management_lease(&state, || unexpose_from(path, &state))
}

fn with_management_lease<T>(
    state: &State,
    operation: impl FnOnce() -> AppResult<T>,
) -> AppResult<T> {
    let lease = lease_registry(state)?.acquire(LeaseKind::Management)?;
    finish_with(operation(), lease.release(), "lease release")
}

fn expose_from(args: &ExposeArgs, state: &State) -> AppResult<String> {
    let command = &args.command;
    let destination = match &args.to {
        Some(destination) => destination.clone(),
        None if args.docker => docker_plugin_directory(&state.account_home)?.join(command),
        None => return Err(AppError::usage("--to is required without --docker")),
    };
    if args.docker {
        for name in [command.as_str(), &file_name(&destination)?] {
            // Docker finds plugins by this prefix, and PixiEden recognizes its own by it.
            if !name.starts_with(DOCKER_PREFIX) || name == DOCKER_PREFIX {
                return Err(AppError::usage(format!(
                    "a Docker CLI plugin must be named docker-NAME: {name}"
                )));
            }
        }
    } else if args.package.is_some() {
        return Err(AppError::usage("--package is available only with --docker"));
    }
    // A Docker plugin usually lives in an environment and package of the same name.
    let requested_environment = args
        .environment
        .as_deref()
        .or(args.docker.then_some(command));
    let (environment, target) = resolve_command(state, command, requested_environment)?;
    let docker_package = if args.docker {
        let package = args.package.as_ref().unwrap_or(&environment).clone();
        package_version(state, &environment, &package)?;
        Some(package)
    } else {
        None
    };

    require_host_local(state, &destination)?;
    let parent = parent(&destination)?;
    if args.docker {
        ensure_owned_directory(parent)?;
    }
    let destination = validate_owned_directory(parent)?.join(file_name(&destination)?);
    let record_file = record_file(&destination)?;
    for path in [&destination, &record_file] {
        if path_is_occupied(path) {
            return Err(AppError::new(
                ErrorKind::User,
                format!("refusing to replace an existing file: {}", path.display()),
            ));
        }
    }
    let record = ExposureRecord {
        record_version: RECORD_VERSION,
        machine_id: state.machine_id.clone(),
        link: if args.docker {
            state.binary.path.clone()
        } else {
            target.clone()
        },
        environment,
        command: command.clone(),
        target_sha256: sha256_file(&target)?,
        target,
        docker_package,
        destination,
    };
    // With the record first, `unexpose` can clean up after a crash between the two steps.
    atomic_write(AtomicWrite::new(&record_file, &to_json(&record)?, 0o600))?;
    if let Err(error) = symlink(&record.link, &record.destination) {
        let failure = AppError::new(
            ErrorKind::System,
            format!("could not create {}: {error}", record.destination.display()),
        );
        return finish_with(
            Err(failure),
            fs::remove_file(&record_file),
            "removing the exposure record",
        );
    }
    Ok(format!(
        "Exposed {command} at {}",
        record.destination.display()
    ))
}

fn unexpose_from(path: &Path, state: &State) -> AppResult<String> {
    let destination = canonical_destination(path)?;
    let record_file = record_file(&destination)?;
    let (record, serialized) = load_record(&destination, state)?;
    if path_is_occupied(&destination) {
        record.verify_link()?;
        // Pixi Global may already have removed the command; the link itself is still ours.
        if path_is_occupied(&record.target) {
            record.verify_target()?;
        }
        fs::remove_file(&destination).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not remove {}: {error}", destination.display()),
            )
        })?;
    }
    remove_verified_regular(&record_file, &sha256_bytes(&serialized))?;
    Ok(format!("Removed exposure {}", destination.display()))
}

impl ExposureRecord {
    pub fn verify_link(&self) -> AppResult {
        if fs::read_link(&self.destination).is_ok_and(|link| link == self.link) {
            return Ok(());
        }
        Err(AppError::new(
            ErrorKind::User,
            format!(
                "{} is no longer the link that PixiEden created",
                self.destination.display()
            ),
        ))
    }

    pub fn verify_target(&self) -> AppResult {
        validate_owned_regular_file(&self.target)?;
        if sha256_file(&self.target)? == self.target_sha256 {
            return Ok(());
        }
        Err(AppError::new(
            ErrorKind::User,
            format!(
                "the exposed command changed: {}; if you changed it through Pixi Global, remove it with `pixi-eden run pixi global expose remove {}`, then unexpose and expose it again",
                self.target.display(),
                self.command
            ),
        ))
    }
}

/// Load the record of a link and require that it was made for this machine.
pub fn load_record(destination: &Path, state: &State) -> AppResult<(ExposureRecord, Vec<u8>)> {
    let path = record_file(destination)?;
    if !path_is_occupied(&path) {
        return Err(AppError::new(
            ErrorKind::User,
            format!("{} was not exposed by PixiEden", destination.display()),
        ));
    }
    let serialized = read_owned_file(&path)?;
    let record: ExposureRecord = serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid exposure record {}: {error}", path.display()),
        )
    })?;
    if record.record_version != RECORD_VERSION
        || record.destination != destination
        || record.machine_id != state.machine_id
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "the exposure record belongs to another machine or path: {}",
                path.display()
            ),
        ));
    }
    Ok((record, serialized))
}

/// Resolve links and `..` in the directory of a destination, but not the destination itself.
pub fn canonical_destination(path: &Path) -> AppResult<PathBuf> {
    let parent = parent(path)?;
    let canonical = parent.canonicalize().map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("could not resolve {}: {error}", parent.display()),
        )
    })?;
    Ok(canonical.join(file_name(path)?))
}

fn parent(path: &Path) -> AppResult<&Path> {
    validate_absolute_path(path)?;
    path.parent()
        .ok_or_else(|| AppError::usage("an exposure path must name a file"))
}

fn file_name(path: &Path) -> AppResult<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| AppError::usage("an exposure path must name a file"))
}

fn record_file(destination: &Path) -> AppResult<PathBuf> {
    let name = file_name(destination)?;
    Ok(destination.with_file_name(format!(".{name}.pixi-eden-exposure")))
}

fn docker_plugin_directory(account_home: &Path) -> AppResult<PathBuf> {
    let config = match env::var_os("DOCKER_CONFIG").filter(|value| !value.is_empty()) {
        Some(config) => std::path::absolute(config).map_err(|error| {
            AppError::new(
                ErrorKind::System,
                format!("could not resolve DOCKER_CONFIG: {error}"),
            )
        })?,
        None => account_home.join(".docker"),
    };
    Ok(config.join("cli-plugins"))
}

/// Find the environment that exposes a command, and the executable that Pixi made for it.
fn resolve_command(
    state: &State,
    command: &str,
    requested_environment: Option<&str>,
) -> AppResult<(String, PathBuf)> {
    let is_safe =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+');
    if command.is_empty() || command.starts_with('.') || !command.bytes().all(is_safe) {
        return Err(AppError::usage(format!("unsafe command name: {command}")));
    }
    let environments: Vec<_> = pixi_global::list(state)?
        .into_iter()
        .filter(|environment| {
            requested_environment.is_none_or(|requested| requested == environment.name)
                && environment
                    .exposed
                    .iter()
                    .any(|exposure| exposure.exposed_name == command)
        })
        .map(|environment| environment.name)
        .collect();
    match environments.as_slice() {
        [environment] => {
            let target = state.pixi_home.join("bin").join(command);
            validate_owned_regular_file(&target)?;
            Ok((environment.clone(), target))
        }
        [] => Err(AppError::new(
            ErrorKind::User,
            match requested_environment {
                Some(environment) => format!(
                    "Pixi Global environment {environment:?} does not expose {command:?}; choose another with --environment, or install it with `pixi-eden run pixi global install`"
                ),
                None => format!(
                    "Pixi Global does not expose {command:?}; install it with `pixi-eden run pixi global install`"
                ),
            },
        )),
        several => Err(AppError::new(
            ErrorKind::User,
            format!(
                "several environments expose {command:?}; choose one with --environment: {}",
                several.join(", ")
            ),
        )),
    }
}

pub fn package_version(state: &State, environment: &str, package: &str) -> AppResult<String> {
    pixi_global::list(state)?
        .into_iter()
        .filter(|candidate| candidate.name == environment)
        .flat_map(|candidate| candidate.dependencies)
        .find(|dependency| dependency.name == package)
        .map(|dependency| dependency.version)
        .ok_or_else(|| {
            AppError::new(
                ErrorKind::User,
                format!(
                    "Pixi Global environment {environment:?} does not contain package {package:?}; choose another with --package"
                ),
            )
        })
}

/// Refuse destinations that other hosts see, because the target exists only on this one.
fn require_host_local(state: &State, destination: &Path) -> AppResult {
    if state.home_mode != HomeMode::Nfs {
        return Ok(());
    }
    let existing = parent(destination)?
        .ancestors()
        .find(|ancestor| path_is_occupied(ancestor))
        .expect("the root directory exists");
    let existing = existing.canonicalize().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve {}: {error}", existing.display()),
        )
    })?;
    if destination.starts_with(&state.account_home)
        || existing.starts_with(&state.account_home)
        || matches!(filesystem_kind(&existing), Ok(FilesystemKind::Nfs))
    {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "{} is shared with other hosts, which cannot run this command; choose a path under {}",
                destination.display(),
                state.local_home.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::fixture::Fixture;
    use eden_core::lease::LeaseRegistry;
    use eden_test_support::write_executable;

    /// A fixture whose Pixi Global exposes `jq` from two environments under different names.
    pub fn fixture() -> Fixture {
        let fixture = Fixture::new();
        provide(&fixture);
        fixture
    }

    fn provide(fixture: &Fixture) {
        fixture.set_global(
            r#"[
              {"name":"jq","exposed":[{"exposed_name":"jj","executable":"jq"}]},
              {"name":"other","exposed":[{"exposed_name":"jq","executable":"jq"},{"exposed_name":"jj2","executable":"jq"}]},
              {"name":"third","exposed":[{"exposed_name":"jj2","executable":"jq"}]},
              {"name":"docker-compose","exposed":[{"exposed_name":"docker-compose","executable":"docker-compose"}],
               "dependencies":[{"name":"docker-compose","version":"2.30.0"}]}
            ]"#,
        );
        for name in ["jj", "jq", "jj2", "docker-compose"] {
            write_executable(
                &fixture.state.pixi_home.join("bin").join(name),
                format!("#!/bin/sh\necho {name}\n"),
            );
        }
        fs::create_dir(fixture.context.root().join("bin")).unwrap();
    }

    pub fn arguments(command: &str, to: &Path) -> ExposeArgs {
        ExposeArgs {
            command: command.to_owned(),
            to: Some(to.to_path_buf()),
            docker: false,
            environment: None,
            package: None,
        }
    }

    #[test]
    fn the_exposed_name_selects_the_executable() {
        let fixture = fixture();
        let state = &fixture.state;
        let destination = fixture.context.root().join("bin/tool");

        expose_from(&arguments("jj", &destination), state).unwrap();

        assert_eq!(
            fs::read_link(&destination).unwrap(),
            state.pixi_home.join("bin/jj")
        );
        unexpose_from(&destination, state).unwrap();
        assert_eq!(
            fs::read_dir(fixture.context.root().join("bin"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn ambiguous_unknown_and_unsafe_commands_are_refused() {
        let fixture = fixture();
        let destination = fixture.context.root().join("bin/tool");
        for command in ["jj2", "missing", "../jj", "", ".hidden"] {
            assert!(expose_from(&arguments(command, &destination), &fixture.state).is_err());
        }
        let chosen = ExposeArgs {
            environment: Some("third".to_owned()),
            ..arguments("jj2", &destination)
        };
        expose_from(&chosen, &fixture.state).unwrap();
    }

    #[test]
    fn existing_files_are_never_replaced() {
        let fixture = fixture();
        let destination = fixture.context.root().join("bin/tool");
        fs::write(&destination, b"mine").unwrap();
        assert!(expose_from(&arguments("jj", &destination), &fixture.state).is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"mine");
        assert!(unexpose_from(&destination, &fixture.state).is_err());
    }

    #[test]
    fn unexpose_removes_only_an_unchanged_exposure() {
        let fixture = fixture();
        let state = &fixture.state;
        let destination = fixture.context.root().join("bin/tool");
        let target = state.pixi_home.join("bin/jj");
        let expose = || expose_from(&arguments("jj", &destination), state).unwrap();

        expose();
        fs::write(&target, b"changed").unwrap();
        assert!(unexpose_from(&destination, state).is_err());
        // `pixi global expose remove` may run first.
        fs::remove_file(&target).unwrap();
        unexpose_from(&destination, state).unwrap();
        assert!(!path_is_occupied(&destination));

        write_executable(&target, "#!/bin/sh\n");
        expose();
        fs::remove_file(&destination).unwrap();
        symlink("/elsewhere", &destination).unwrap();
        assert!(unexpose_from(&destination, state).is_err());
        assert!(path_is_occupied(&destination));

        // An earlier attempt may have removed only the link.
        fs::remove_file(&destination).unwrap();
        unexpose_from(&destination, state).unwrap();
        expose();
    }

    #[test]
    fn an_exposure_survives_updates_but_not_another_machine() {
        let fixture = fixture();
        let destination = fixture.context.root().join("bin/tool");
        expose_from(&arguments("jj", &destination), &fixture.state).unwrap();
        let mut other = fixture.state.clone();
        other.machine_id = "other".to_owned();
        assert!(unexpose_from(&destination, &other).is_err());

        let mut updated = fixture.state.clone();
        updated.generation += 1;
        unexpose_from(&destination, &updated).unwrap();
    }

    #[test]
    fn docker_plugins_link_to_pixi_eden_and_need_the_prefix() {
        let fixture = fixture();
        let bin = fixture.context.root().join("docker/cli-plugins");
        let plugin = |command: &str, name: &str| ExposeArgs {
            docker: true,
            ..arguments(command, &bin.join(name))
        };
        for (command, name) in [
            ("docker-compose", "compose"),
            ("docker-compose", "docker-"),
            ("jj", "docker-jj"),
        ] {
            assert!(expose_from(&plugin(command, name), &fixture.state).is_err());
        }
        assert!(!bin.exists());

        expose_from(&plugin("docker-compose", "docker-compose"), &fixture.state).unwrap();
        assert_eq!(
            fs::read_link(bin.join("docker-compose")).unwrap(),
            fixture.state.binary.path
        );
    }

    #[test]
    fn management_leases_block_removal_only_while_they_are_held() {
        let fixture = fixture();
        let lease_dir = fixture.installation().lease_dir();
        with_management_lease(&fixture.state, || {
            let registry = LeaseRegistry::new(&lease_dir, "test-machine", 1)?;
            assert!(registry.begin_deletion().is_err());
            Ok(())
        })
        .unwrap();
        let registry = LeaseRegistry::new(&lease_dir, "test-machine", 1).unwrap();
        // The public commands must fail rather than change files during a removal.
        let deletion = registry.begin_deletion().unwrap();
        assert!(with_management_lease(&fixture.state, || Ok(())).is_err());
        deletion.finish().unwrap();
    }

    #[test]
    fn nfs_mode_refuses_destinations_that_other_hosts_see() {
        let fixture = Fixture::nfs();
        provide(&fixture);
        let state = &fixture.state;
        let alias = state.local_home.join("alias");
        symlink(&state.account_home, &alias).unwrap();
        for destination in [
            state.account_home.join(".local/bin/tool"),
            alias.join("tool"),
            alias.join("missing/tool"),
        ] {
            let error = expose_from(&arguments("jj", &destination), state).unwrap_err();
            assert!(error.message().contains("shared with other hosts"));
            assert!(
                error
                    .message()
                    .contains(&state.local_home.display().to_string())
            );
        }
        fs::create_dir(state.local_home.join("bin")).unwrap();
        expose_from(&arguments("jj", &state.local_home.join("bin/tool")), state).unwrap();
    }
}
