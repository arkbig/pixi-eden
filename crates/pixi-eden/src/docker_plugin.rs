use crate::expose::{
    DOCKER_PREFIX, ExposureRecord, canonical_destination, load_record, package_version,
};
use crate::paths::discover;
use eden_core::state::State;
use eden_core::{AppError, AppResult, ErrorKind};
use std::env;
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The subcommand by which Docker asks a plugin to describe itself.
const METADATA: &str = "docker-cli-plugin-metadata";
/// Docker's global options that take a value.
const VALUE_OPTIONS: [&str; 7] = [
    "--config",
    "--context",
    "--host",
    "--log-level",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];
const FLAGS: [&str; 4] = ["--debug", "-D", "--tls", "--tlsverify"];

/// Act as a Docker CLI plugin when this process was started through an exposed link.
///
/// Returns `None` for an ordinary invocation. A delegated command replaces this process.
pub fn dispatch() -> Option<AppResult> {
    let mut arguments = env::args_os();
    let invocation = PathBuf::from(arguments.next()?);
    let name = invocation.file_name()?.to_str()?;
    if !name.starts_with(DOCKER_PREFIX) {
        return None;
    }
    let arguments: Vec<_> = arguments.collect();
    Some(run(&invocation, &arguments))
}

fn run(invocation: &Path, arguments: &[OsString]) -> AppResult {
    let state = discover()?.load_declared()?;
    let destination = resolve_invocation(invocation, env::var_os("PATH").as_deref())?;
    let (record, _) = load_record(&destination, &state)?;
    record.verify_link()?;
    record.verify_target()?;
    match answer(&record, &destination, arguments, &state)? {
        Some(answer) => {
            println!("{answer}");
            Ok(())
        }
        None => {
            let error = command(&record, &state).args(arguments).exec();
            Err(execution_error(&record, error))
        }
    }
}

/// Find the link behind `argv[0]`, which a shell may pass as a bare name.
fn resolve_invocation(invocation: &Path, path: Option<&OsStr>) -> AppResult<PathBuf> {
    let unresolved = |reason: String| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve {}: {reason}", invocation.display()),
        )
    };
    let invocation = if invocation.components().count() == 1 {
        path.map(env::split_paths)
            .into_iter()
            .flatten()
            .map(|directory| directory.join(invocation))
            .find(|candidate| {
                candidate.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
            .ok_or_else(|| unresolved("it is not in PATH".to_owned()))?
    } else {
        invocation.to_path_buf()
    };
    let invocation =
        std::path::absolute(&invocation).map_err(|error| unresolved(error.to_string()))?;
    canonical_destination(&invocation)
}

/// Answer metadata and version queries, whose upstream answers lack the package version.
fn answer(
    record: &ExposureRecord,
    destination: &Path,
    arguments: &[OsString],
    state: &State,
) -> AppResult<Option<String>> {
    let plugin = destination
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix(DOCKER_PREFIX))
        .unwrap_or_default();
    let plugin_arguments = skip_docker_arguments(plugin, arguments);
    let is_metadata = plugin_arguments
        .first()
        .is_some_and(|argument| argument == METADATA);
    let version_format = version_query(plugin_arguments);
    if !is_metadata && version_format.is_none() {
        return Ok(None);
    }
    let package = record.docker_package.as_deref().ok_or_else(|| {
        AppError::new(
            ErrorKind::User,
            format!("{} is not a Docker CLI plugin", destination.display()),
        )
    })?;
    state.pixi.verify()?;
    let version = package_version(state, &record.environment, package)?;
    match version_format {
        Some(format) => Ok(Some(version_text(&record.command, format, &version))),
        None => metadata(record, state, &version).map(Some),
    }
}

/// Skip Docker's global options and the plugin name, which precede the plugin's own arguments.
fn skip_docker_arguments<'a>(plugin: &str, arguments: &'a [OsString]) -> &'a [OsString] {
    let mut rest = arguments;
    while let Some(argument) = rest.first().and_then(|argument| argument.to_str()) {
        let skipped = if VALUE_OPTIONS.contains(&argument) || is_short_option(argument) {
            2
        } else if FLAGS.contains(&argument) || is_joined_option(argument) {
            1
        } else {
            break;
        };
        rest = rest.get(skipped..).unwrap_or_default();
    }
    match rest.split_first() {
        Some((first, own)) if first == plugin => own,
        _ => rest,
    }
}

fn is_short_option(argument: &str) -> bool {
    matches!(argument, "-c" | "-H" | "-l")
}

/// Whether an option and its value form one argument, as in `--context=name` or `-cname`.
fn is_joined_option(argument: &str) -> bool {
    match argument.split_once('=') {
        Some((name, _)) if name.starts_with("--") => {
            VALUE_OPTIONS.contains(&name) || FLAGS.contains(&name)
        }
        _ => {
            !argument.starts_with("--")
                && argument.len() > 2
                && ["-c", "-H", "-l"]
                    .iter()
                    .any(|option| argument.starts_with(option))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionFormat {
    Pretty,
    Short,
    Json,
}

/// Recognize `version` with only options that PixiEden can answer itself.
fn version_query(arguments: &[OsString]) -> Option<VersionFormat> {
    let arguments: Vec<_> = arguments
        .iter()
        .map(|argument| argument.to_str())
        .collect::<Option<_>>()?;
    let (command, options) = arguments.split_first()?;
    if *command != "version" {
        return None;
    }
    match options {
        [] | ["--format=pretty"] | ["--format" | "-f", "pretty"] => Some(VersionFormat::Pretty),
        ["--short"] => Some(VersionFormat::Short),
        ["--format=json"] | ["--format" | "-f", "json"] => Some(VersionFormat::Json),
        _ => None,
    }
}

fn version_text(command: &str, format: VersionFormat, version: &str) -> String {
    match (command, format) {
        ("docker-compose", VersionFormat::Pretty) => format!("Docker Compose version v{version}"),
        ("docker-compose", VersionFormat::Json) => format!("{{\"version\":\"v{version}\"}}"),
        ("docker-buildx", _) => format!("github.com/docker/buildx v{version}"),
        _ => version.to_owned(),
    }
}

/// Query the plugin's own metadata and insert the package version.
fn metadata(record: &ExposureRecord, state: &State, version: &str) -> AppResult<String> {
    let output = command(record, state)
        .arg(METADATA)
        .output()
        .map_err(|error| execution_error(record, error))?;
    if !output.status.success() {
        return Err(AppError::external(
            "Docker plugin metadata query",
            output.status,
        ));
    }
    let invalid = |error: String| {
        AppError::new(
            ErrorKind::External,
            format!("invalid Docker plugin metadata: {error}"),
        )
    };
    let mut metadata: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&output.stdout).map_err(|error| invalid(error.to_string()))?;
    metadata.insert("Version".to_owned(), format!("v{version}").into());
    serde_json::to_string(&metadata).map_err(|error| invalid(error.to_string()))
}

fn command(record: &ExposureRecord, state: &State) -> Command {
    let mut command = Command::new(&record.target);
    command.env("PIXI_HOME", &state.pixi_home);
    command
}

fn execution_error(record: &ExposureRecord, error: std::io::Error) -> AppError {
    AppError::new(
        ErrorKind::External,
        format!("could not execute {}: {error}", record.target.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::write_executable;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn strings(arguments: &[&str]) -> Vec<OsString> {
        arguments.iter().map(OsString::from).collect()
    }

    #[test]
    fn docker_global_options_precede_the_plugin_arguments() {
        for global in [
            &[][..],
            &["--context", "remote"],
            &["--context=remote", "-D"],
            &["-c", "remote", "-lerror"],
            &[
                "--host",
                "tcp://h",
                "--tls",
                "--tlscacert=ca",
                "--tlskey",
                "k",
            ],
            &["-Htcp://h", "--log-level", "error", "--config", "/tmp"],
            &["--tlsverify=false", "--debug"],
        ] {
            for own in [&["version", "--short"][..], &["up", "--context", "x"]] {
                let arguments = strings(&[global, &["compose"], own].concat());
                assert_eq!(skip_docker_arguments("compose", &arguments), strings(own));
            }
        }
        let standalone = strings(&["version"]);
        assert_eq!(skip_docker_arguments("compose", &standalone), standalone);
        assert!(skip_docker_arguments("compose", &strings(&["--context"])).is_empty());
    }

    #[test]
    fn only_plain_version_queries_are_answered() {
        let query = |arguments: &[&str]| version_query(&strings(arguments));
        assert_eq!(query(&["version"]), Some(VersionFormat::Pretty));
        assert_eq!(query(&["version", "--short"]), Some(VersionFormat::Short));
        assert_eq!(
            query(&["version", "--format", "json"]),
            Some(VersionFormat::Json)
        );
        for delegated in [
            &["run", "service", "version"][..],
            &["version", "--help"],
            &["version", "json"],
            &[],
        ] {
            assert_eq!(query(delegated), None);
        }
        assert_eq!(
            version_text("docker-compose", VersionFormat::Short, "2.30.0"),
            "2.30.0"
        );
        assert_eq!(
            version_text("docker-buildx", VersionFormat::Pretty, "1.2.3"),
            "github.com/docker/buildx v1.2.3"
        );
    }

    #[test]
    fn a_link_is_found_by_name_relative_path_and_alias() {
        let fixture = crate::expose::tests::fixture();
        let bin = fixture.context.root().join("bin");
        let link = bin.join("docker-compose");
        write_executable(&fixture.context.root().join("program"), "#!/bin/sh\n");
        symlink(fixture.context.root().join("program"), &link).unwrap();
        // A file that cannot be executed does not hide a later one, as in a shell.
        let decoy = fixture.context.root().join("decoy");
        fs::create_dir(&decoy).unwrap();
        fs::write(decoy.join("docker-compose"), b"").unwrap();
        let path = env::join_paths([&decoy, &bin]).unwrap();

        let name = Path::new("docker-compose");
        assert_eq!(resolve_invocation(name, Some(&path)).unwrap(), link);
        assert!(resolve_invocation(name, None).is_err());
        let dotted = fixture.context.home().join("../bin/docker-compose");
        assert_eq!(resolve_invocation(&dotted, None).unwrap(), link);
        let alias = fixture.context.root().join("alias");
        symlink(&bin, &alias).unwrap();
        assert_eq!(
            resolve_invocation(&alias.join("docker-compose"), None).unwrap(),
            link
        );
    }
}
