use crate::dependencies::PIXI_VERSION;
use crate::paths::{CreatedDirectories, discover};
use crate::runtime::{activation_exports, shell_quote};
use crate::{GenerateArgs, GenerateFormat};
use eden_core::atomic::{AtomicWrite, atomic_write, atomic_write_many, backup_path};
use eden_core::safe_fs::{
    path_is_occupied, read_owned_file, validate_owned_directory, validate_owned_regular_file,
};
use eden_core::state::State;
use eden_core::{AppError, AppResult, ErrorKind};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use toml::Value;

const BLOCK_BEGIN: &str = "# >>> pixi-eden managed direnv >>>";
const BLOCK_END: &str = "# <<< pixi-eden managed direnv <<<";
const DOCKERFILE_TEMPLATE: &str = include_str!("../templates/dockerfile/Dockerfile.tmpl");
const DOCKERIGNORE_TEMPLATE: &str = include_str!("../templates/dockerfile/.dockerignore.tmpl");
const DEVCONTAINER_DOCKERFILE_TEMPLATE: &str =
    include_str!("../templates/devcontainer/Dockerfile.tmpl");
const DEVCONTAINER_JSON_TEMPLATE: &str =
    include_str!("../templates/devcontainer/devcontainer.tmpl.json");
const COMPOSE_TEMPLATE: &str = include_str!("../templates/devcontainer/compose.tmpl.yaml");
const COMPOSE_OVERRIDE_TEMPLATE: &str =
    include_str!("../templates/devcontainer/compose.override.tmpl.yaml");
const POST_CREATE_TEMPLATE: &str =
    include_str!("../templates/devcontainer/postCreateCommand.tmpl.sh");
const DEVCONTAINER_GITIGNORE_TEMPLATE: &str =
    include_str!("../templates/devcontainer/.gitignore.tmpl");

#[derive(Debug, Clone, PartialEq, Eq)]
struct Project {
    root: PathBuf,
    manifest: PathBuf,
    lock: PathBuf,
}

pub fn generate(args: &GenerateArgs) -> AppResult<String> {
    let is_direnv = args.format == GenerateFormat::Direnv;
    if is_direnv && args.force {
        return Err(AppError::usage("generate direnv does not accept --force"));
    }
    if !is_direnv && args.print_envrc {
        return Err(AppError::usage(
            "--print-envrc is available only for direnv",
        ));
    }
    let current = env::current_dir().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve the current directory: {error}"),
        )
    })?;
    let project = discover_project(&current)?;
    match args.format {
        GenerateFormat::Direnv if args.print_envrc => {
            Ok(direnv_activation(&project, &discover()?.load()?))
        }
        GenerateFormat::Direnv => write_envrc(&project),
        GenerateFormat::Dockerfile => {
            write_files("Dockerfile", &dockerfile_outputs(&project)?, args.force)
        }
        GenerateFormat::Devcontainer => {
            write_files("DevContainer", &devcontainer_outputs(&project), args.force)
        }
    }
}

/// Create the `.envrc`, or update only the managed block of an existing one.
fn write_envrc(project: &Project) -> AppResult<String> {
    let path = project.root.join(".envrc");
    let block = managed_block();
    let (existing, mode) = if path_is_occupied(&path) {
        let contents = read_text(&path)?;
        let mode = fs::symlink_metadata(&path)
            .map_err(|error| inspect_error(&path, error))?
            .permissions()
            .mode();
        (Some(contents), mode & 0o777)
    } else {
        (None, 0o644)
    };
    let contents = match &existing {
        Some(existing) => replace_block(existing, &block, &path)?,
        None => format!("{block}\n"),
    };
    if !path_is_occupied(&project.lock) {
        eprintln!(
            "[{}] WARN pixi.lock is missing; run `pixi lock`, then `direnv allow`",
            crate::PROGRAM
        );
    }
    if existing.as_ref() == Some(&contents) {
        return Ok(format!("{} is already up to date", path.display()));
    }
    atomic_write(AtomicWrite::new(&path, contents.as_bytes(), mode))?;
    Ok(format!("Generated {}", path.display()))
}

#[derive(Debug)]
struct GeneratedFile {
    path: PathBuf,
    contents: Vec<u8>,
    mode: u32,
}

fn dockerfile_outputs(project: &Project) -> AppResult<Vec<GeneratedFile>> {
    let has_lock = path_is_occupied(&project.lock);
    let install = if has_lock {
        "pixi install --locked"
    } else {
        "pixi install"
    };
    let copy = if has_local_dependency(&read_manifest(&project.manifest)?) {
        // Pixi reads the sources of local packages while it installs them.
        "COPY . .".to_owned()
    } else {
        let mut sources = vec![
            project
                .manifest
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        ];
        if has_lock {
            sources.push("pixi.lock".to_owned());
        }
        sources.extend(package_metadata_files(&project.root)?);
        format!("COPY {} ./", sources.join(" "))
    };
    let dockerfile = DOCKERFILE_TEMPLATE
        .replace(
            "@@PIXI_VERSION_ARG@@",
            &format!("ARG PIXI_VERSION={PIXI_VERSION}"),
        )
        .replace(
            "@@BUILDER_FROM@@",
            "FROM ghcr.io/prefix-dev/pixi:${PIXI_VERSION}-trixie AS builder",
        )
        .replace(
            "@@RUNNER_FROM@@",
            "FROM ghcr.io/prefix-dev/pixi:${PIXI_VERSION}-trixie-slim AS runner",
        )
        .replace("@@COPY_LINE@@", &copy)
        .replace("@@INSTALL_COMMAND@@", install);
    Ok(vec![
        GeneratedFile {
            path: project.root.join("Dockerfile"),
            contents: dockerfile.into_bytes(),
            mode: 0o644,
        },
        GeneratedFile {
            path: project.root.join(".dockerignore"),
            contents: DOCKERIGNORE_TEMPLATE.as_bytes().to_vec(),
            mode: 0o644,
        },
    ])
}

/// List the README and license files that package builds commonly refer to.
fn package_metadata_files(root: &Path) -> AppResult<Vec<String>> {
    let mut names: Vec<_> = fs::read_dir(root)
        .map_err(|error| inspect_error(root, error))?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("README") || name.starts_with("LICENSE"))
        .filter(|name| !name.contains(char::is_whitespace))
        .collect();
    names.sort();
    Ok(names)
}

/// Whether any dependency table refers to a package by a path in the project.
fn has_local_dependency(value: &Value) -> bool {
    let Some(table) = value.as_table() else {
        return false;
    };
    table.iter().any(|(key, value)| {
        let is_local = key.ends_with("dependencies")
            && value.as_table().is_some_and(|dependencies| {
                dependencies
                    .values()
                    .any(|dependency| dependency.get("path").is_some())
            });
        is_local || has_local_dependency(value)
    })
}

fn devcontainer_outputs(project: &Project) -> Vec<GeneratedFile> {
    let devcontainer = project.root.join(".devcontainer");
    let dockerfile = DEVCONTAINER_DOCKERFILE_TEMPLATE
        .replace(
            "@@PIXI_VERSION_ARG@@",
            &format!("ARG PIXI_VERSION={PIXI_VERSION}"),
        )
        .replace(
            "@@PIXI_PROVIDER_FROM@@",
            "FROM ghcr.io/prefix-dev/pixi:${PIXI_VERSION}-noble AS pixi-provider",
        );
    vec![
        GeneratedFile {
            path: devcontainer.join("Dockerfile"),
            contents: dockerfile.into_bytes(),
            mode: 0o644,
        },
        GeneratedFile {
            path: devcontainer.join("devcontainer.json"),
            contents: DEVCONTAINER_JSON_TEMPLATE.as_bytes().to_vec(),
            mode: 0o644,
        },
        GeneratedFile {
            path: devcontainer.join("compose.yaml"),
            contents: COMPOSE_TEMPLATE.as_bytes().to_vec(),
            mode: 0o644,
        },
        GeneratedFile {
            path: devcontainer.join("compose.override.yaml"),
            contents: COMPOSE_OVERRIDE_TEMPLATE.as_bytes().to_vec(),
            mode: 0o644,
        },
        GeneratedFile {
            path: devcontainer.join(".gitignore"),
            contents: DEVCONTAINER_GITIGNORE_TEMPLATE.as_bytes().to_vec(),
            mode: 0o644,
        },
        GeneratedFile {
            path: devcontainer.join("postCreateCommand.sh"),
            contents: POST_CREATE_TEMPLATE.as_bytes().to_vec(),
            mode: 0o755,
        },
        GeneratedFile {
            path: project.root.join(".dockerignore"),
            contents: DOCKERIGNORE_TEMPLATE.as_bytes().to_vec(),
            mode: 0o644,
        },
    ]
}

/// Write every file or none, keeping one backup of each replaced file.
fn write_files(kind: &str, outputs: &[GeneratedFile], force: bool) -> AppResult<String> {
    let mut writes = Vec::new();
    for output in outputs {
        if path_is_occupied(&output.path) {
            if read_owned_file(&output.path)? == output.contents {
                continue;
            }
            if !force {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "refusing to overwrite {}; use --force to replace it and keep a backup",
                        output.path.display()
                    ),
                ));
            }
        }
        writes.push(AtomicWrite::new(
            &output.path,
            &output.contents,
            output.mode,
        ));
    }
    let mut created = CreatedDirectories::default();
    let written = writes
        .iter()
        .try_for_each(|write| {
            created
                .ensure(write.path().parent().expect("outputs are in the project"))
                .map(drop)
        })
        .and_then(|()| Ok(atomic_write_many(&writes, backup_path)?));
    if let Err(error) = written {
        created.remove_empty();
        return Err(error);
    }
    Ok(format!("Generated {} {kind} file(s)", writes.len()))
}

fn direnv_activation(project: &Project, state: &State) -> String {
    format!(
        "{exports}\
watch_file {manifest}\n\
if [ ! -f {lock} ]; then\n\
  log_error 'pixi.lock is missing; run `pixi lock`, then `direnv allow`'\n\
  return 1\n\
fi\n\
watch_file {lock}\n\
layout pixi\n",
        exports = activation_exports(state),
        manifest = shell_quote(project.manifest.as_os_str()),
        lock = shell_quote(project.lock.as_os_str())
    )
}

/// Find the nearest project, where `pixi.toml` takes precedence over `pyproject.toml`.
fn discover_project(start: &Path) -> AppResult<Project> {
    let start = validate_owned_directory(start)?;
    for root in start.ancestors() {
        for name in ["pixi.toml", "pyproject.toml"] {
            let manifest = root.join(name);
            if !path_is_occupied(&manifest) {
                continue;
            }
            let value = read_manifest(&manifest)?;
            let definition = if name == "pixi.toml" {
                Some(&value)
            } else {
                value.get("tool").and_then(|tool| tool.get("pixi"))
            };
            let is_workspace = definition.is_some_and(|definition| {
                ["workspace", "project"]
                    .iter()
                    .any(|key| definition.get(key).is_some_and(Value::is_table))
            });
            if !is_workspace {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!("{} does not define a Pixi workspace", manifest.display()),
                ));
            }
            let lock = root.join("pixi.lock");
            if path_is_occupied(&lock) {
                validate_owned_regular_file(&lock)?;
            }
            return Ok(Project {
                root: root.to_path_buf(),
                manifest,
                lock,
            });
        }
    }
    Err(AppError::new(
        ErrorKind::User,
        format!(
            "no pixi.toml or pyproject.toml found at or above {}",
            start.display()
        ),
    ))
}

fn read_manifest(path: &Path) -> AppResult<Value> {
    toml::from_str(&read_text(path)?).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("malformed project definition {}: {error}", path.display()),
        )
    })
}

fn read_text(path: &Path) -> AppResult<String> {
    String::from_utf8(read_owned_file(path)?).map_err(|_| {
        AppError::new(
            ErrorKind::User,
            format!("{} is not UTF-8 text", path.display()),
        )
    })
}

fn inspect_error(path: &Path, error: std::io::Error) -> AppError {
    AppError::new(
        ErrorKind::System,
        format!("could not inspect {}: {error}", path.display()),
    )
}

fn managed_block() -> String {
    format!(
        "{BLOCK_BEGIN}\n\
if ! command -v pixi-eden >/dev/null 2>&1; then\n\
  log_error 'pixi-eden is required for this .envrc'\n\
  return 1\n\
fi\n\
activation=\"$(pixi-eden generate direnv --print-envrc)\" || return 1\n\
eval \"$activation\"\n\
{BLOCK_END}"
    )
}

fn replace_block(existing: &str, block: &str, path: &Path) -> AppResult<String> {
    let Some(begin) = existing.find(BLOCK_BEGIN) else {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "existing .envrc is not managed by PixiEden: {}",
                path.display()
            ),
        ));
    };
    let end_start = existing[begin + BLOCK_BEGIN.len()..]
        .find(BLOCK_END)
        .map(|offset| begin + BLOCK_BEGIN.len() + offset)
        .ok_or_else(|| {
            AppError::new(
                ErrorKind::User,
                format!("managed .envrc block is incomplete: {}", path.display()),
            )
        })?;
    let end = end_start + BLOCK_END.len();
    let mut updated = String::with_capacity(existing.len() + block.len());
    updated.push_str(&existing[..begin]);
    updated.push_str(block);
    updated.push_str(&existing[end..]);
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Fixture;
    use eden_core::safe_fs::ensure_owned_directory;
    use eden_test_support::TestContext;
    use std::process::Command;

    const MANIFEST: &str = "[workspace]\nname = \"sample\"\n";

    fn project(context: &TestContext, manifest: &str) -> Project {
        let root = ensure_owned_directory(&context.root().join("project")).unwrap();
        fs::write(root.join("pixi.toml"), manifest).unwrap();
        discover_project(&root).unwrap()
    }

    fn is_valid_bash(path: &Path) -> bool {
        Command::new("bash")
            .arg("-n")
            .arg(path)
            .status()
            .unwrap()
            .success()
    }

    #[test]
    fn prefers_pixi_manifest_and_finds_nearest_root() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("project")).unwrap();
        let nested = ensure_owned_directory(&root.join("src/nested")).unwrap();
        std::fs::write(root.join("pixi.toml"), "[workspace]\nname = \"sample\"\n").unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[tool.pixi.workspace]\nchannels = []\n",
        )
        .unwrap();

        let project = discover_project(&nested).unwrap();

        assert_eq!(project.root, root);
        assert_eq!(project.manifest, root.join("pixi.toml"));
    }

    #[test]
    fn pyproject_fallback_and_missing_or_malformed_are_distinct() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("project")).unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[tool.pixi.workspace]\nchannels = []\n",
        )
        .unwrap();
        assert_eq!(
            discover_project(&root).unwrap().manifest,
            root.join("pyproject.toml")
        );
        std::fs::write(root.join("pyproject.toml"), "not = [valid").unwrap();
        assert!(discover_project(&root).is_err());
        let empty = context.root().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(discover_project(&empty).is_err());
    }

    #[test]
    fn rejects_symlink_manifest() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("project")).unwrap();
        let target = context.write_fixture("target.toml", "[workspace]\n");
        std::os::unix::fs::symlink(target, root.join("pixi.toml")).unwrap();

        assert!(discover_project(&root).is_err());
    }

    #[test]
    fn managed_block_is_idempotent_and_preserves_surrounding_content() {
        let path = Path::new("/tmp/example/.envrc");
        let original = format!("before\n{}\nold\n{}\nafter\n", BLOCK_BEGIN, BLOCK_END);

        let updated = replace_block(&original, &managed_block(), path).unwrap();
        let updated_again = replace_block(&updated, &managed_block(), path).unwrap();

        assert_eq!(updated, updated_again);
        assert!(updated.starts_with("before\n"));
        assert!(updated.ends_with("\nafter\n"));
    }

    #[test]
    fn existing_unmanaged_envrc_is_protected() {
        assert!(replace_block("user content\n", &managed_block(), Path::new(".envrc")).is_err());
    }

    #[test]
    fn every_change_updates_only_the_managed_block() {
        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        let envrc = project.root.join(".envrc");
        let mode = || fs::metadata(&envrc).unwrap().permissions().mode() & 0o777;

        write_envrc(&project).unwrap();
        assert_eq!(mode(), 0o644);
        assert!(is_valid_bash(&envrc));
        let block = fs::read_to_string(&envrc).unwrap();
        fs::set_permissions(&envrc, fs::Permissions::from_mode(0o640)).unwrap();
        // The second and later changes must not depend on a leftover backup.
        for old in ["first", "second", "third"] {
            let outdated = format!("before\n{BLOCK_BEGIN}\n{old}\n{BLOCK_END}\nafter\n");
            fs::write(&envrc, outdated).unwrap();
            write_envrc(&project).unwrap();
            assert_eq!(
                fs::read_to_string(&envrc).unwrap(),
                format!("before\n{block}after\n")
            );
            assert_eq!(mode(), 0o640);
        }
        assert!(!project.root.join(".envrc.bak").exists());
    }

    #[test]
    fn activation_watches_the_project_and_requires_a_lock() {
        let fixture = Fixture::new();
        let project = project(&fixture.context, MANIFEST);

        let activation = direnv_activation(&project, &fixture.state);

        assert!(activation.starts_with(&activation_exports(&fixture.state)));
        for expected in [
            format!("watch_file '{}'", project.manifest.display()),
            format!("watch_file '{}'", project.lock.display()),
            "return 1".to_owned(),
            "layout pixi".to_owned(),
        ] {
            assert!(activation.contains(&expected));
        }
        assert!(is_valid_bash(
            &fixture.context.write_fixture("activation", &activation)
        ));
    }

    #[test]
    fn existing_files_are_replaced_only_by_force_and_backed_up_once() {
        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        let dockerfile = project.root.join("Dockerfile");
        let write =
            |force| write_files("Dockerfile", &dockerfile_outputs(&project).unwrap(), force);

        write(false).unwrap();
        write(false).unwrap();
        fs::write(&dockerfile, b"mine").unwrap();
        assert!(write(false).is_err());
        write(true).unwrap();
        assert_eq!(
            fs::read(project.root.join("Dockerfile.bak")).unwrap(),
            b"mine"
        );
        assert!(!project.root.join(".dockerignore.bak").exists());

        fs::write(&dockerfile, b"mine again").unwrap();
        fs::write(project.root.join(".dockerignore"), b"mine").unwrap();
        assert!(write(true).is_err());
        assert_eq!(fs::read(&dockerfile).unwrap(), b"mine again");
        assert_eq!(
            fs::read(project.root.join(".dockerignore")).unwrap(),
            b"mine"
        );
    }

    #[test]
    fn a_refused_generation_creates_no_directory() {
        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        fs::write(project.root.join(".dockerignore"), b"mine").unwrap();
        assert!(write_files("DevContainer", &devcontainer_outputs(&project), false).is_err());
        assert!(!project.root.join(".devcontainer").exists());
    }

    fn dockerfile(project: &Project) -> String {
        String::from_utf8(dockerfile_outputs(project).unwrap().remove(0).contents).unwrap()
    }

    #[test]
    fn the_dockerfile_copies_what_the_installation_needs() {
        let context = TestContext::new();
        let sample = project(&context, MANIFEST);
        fs::write(sample.root.join("README.md"), b"").unwrap();
        let unlocked = dockerfile(&sample);
        assert!(unlocked.contains("\nCOPY pixi.toml README.md ./\n"));
        assert!(unlocked.contains("pixi install -e \"$PIXI_ENVIRONMENT_NAME\""));
        assert!(!unlocked.contains("@@"));

        fs::write(&sample.lock, b"").unwrap();
        let locked = dockerfile(&sample);
        assert!(locked.contains("\nCOPY pixi.toml pixi.lock README.md ./\n"));
        assert!(locked.contains("pixi install --locked -e \"$PIXI_ENVIRONMENT_NAME\""));

        for local in [
            "[pypi-dependencies]\nsample = { path = \".\", editable = true }\n",
            "[feature.dev.pypi-dependencies]\nsample = { path = \"lib\" }\n",
            "[target.linux-64.dependencies]\nsample = { path = \"lib\" }\n",
        ] {
            let project = project(&context, &format!("{MANIFEST}{local}"));
            assert!(dockerfile(&project).contains("\nCOPY . .\n"), "{local}");
        }
    }

    #[test]
    fn a_cloned_devcontainer_recreates_its_ignored_override() {
        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        write_files("DevContainer", &devcontainer_outputs(&project), false).unwrap();
        let directory = project.root.join(".devcontainer");
        let post_create = directory.join("postCreateCommand.sh");
        assert!(is_valid_bash(&post_create));
        let mode = fs::metadata(post_create).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);

        let configuration = fs::read_to_string(directory.join("devcontainer.json")).unwrap();
        let initialize = configuration
            .lines()
            .find_map(|line| line.trim().strip_prefix("\"initializeCommand\": "))
            .unwrap();
        let initialize: String = serde_json::from_str(initialize.trim_end_matches(',')).unwrap();
        let override_file = directory.join("compose.override.yaml");
        let run = || {
            let status = Command::new("sh")
                .args(["-c", &initialize])
                .current_dir(&project.root)
                .status();
            assert!(status.unwrap().success());
            fs::read_to_string(&override_file).unwrap()
        };
        let personal = fs::read_to_string(&override_file).unwrap();
        assert_eq!(run(), personal);
        fs::remove_file(&override_file).unwrap();
        assert_eq!(run(), "services: {}\n");
    }
}
