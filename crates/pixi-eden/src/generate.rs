use crate::runtime::{environment_from_state, shell_quote, state_from_environment};
use eden_core::atomic::{AtomicWrite, atomic_write, atomic_write_many};
use eden_core::safe_fs::{
    ensure_owned_directory, validate_owned_directory, validate_owned_regular_file,
};
use eden_core::{AppError, AppResult, ErrorKind};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use toml::Value;

const BLOCK_BEGIN: &str = "# >>> pixi-eden managed direnv >>>";
const BLOCK_END: &str = "# <<< pixi-eden managed direnv <<<";
const PIXI_VERSION: &str = "0.87.0";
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

pub fn generate_direnv() -> AppResult<String> {
    let current = env::current_dir().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve current project directory: {error}"),
        )
    })?;
    generate_direnv_from(&current)
}

fn generate_direnv_from(current: &Path) -> AppResult<String> {
    let project = discover_project(current)?;
    let envrc_path = project.root.join(".envrc");
    let block = managed_block();
    let contents = match fs::symlink_metadata(&envrc_path) {
        Ok(metadata) if metadata.is_file() => {
            validate_owned_regular_file(&envrc_path).map_err(AppError::from)?;
            let existing = fs::read_to_string(&envrc_path).map_err(|error| {
                AppError::new(
                    ErrorKind::System,
                    format!("could not read {}: {error}", envrc_path.display()),
                )
            })?;
            replace_block(&existing, &block, &envrc_path)?
        }
        Ok(_) => {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "refusing to replace unsafe .envrc: {}",
                    envrc_path.display()
                ),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => format!("{block}\n"),
        Err(error) => {
            return Err(AppError::new(
                ErrorKind::System,
                format!("could not inspect {}: {error}", envrc_path.display()),
            ));
        }
    };
    if !project.lock.exists() {
        eprintln!(
            "[pixi-eden] WARN pixi.lock is missing; run `pixi lock`, then run `direnv allow` manually"
        );
    }
    if let Ok(existing) = fs::read(&envrc_path) {
        if existing == contents.as_bytes() {
            return Ok(format!("Generated {} (unchanged)", envrc_path.display()));
        }
    }
    atomic_write(AtomicWrite::new(&envrc_path, contents.as_bytes(), 0o600))
        .map_err(AppError::from)?;
    Ok(format!("Generated {}", envrc_path.display()))
}

pub fn print_direnv_activation() -> AppResult<String> {
    let project = discover_project(&env::current_dir().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve current project directory: {error}"),
        )
    })?)?;
    let state = state_from_environment()?;
    activation_for_project(&project, &state)
}

pub fn generate_container(format: crate::GenerateFormat, force: bool) -> AppResult<String> {
    let current = env::current_dir().map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not resolve current project directory: {error}"),
        )
    })?;
    let project = discover_project(&current)?;
    match format {
        crate::GenerateFormat::Dockerfile => {
            generate_container_files(force, dockerfile_outputs(&project))
        }
        crate::GenerateFormat::Devcontainer => {
            generate_container_files(force, devcontainer_outputs(&project))
        }
        crate::GenerateFormat::Direnv => Err(AppError::usage(
            "direnv must be generated through the direnv integration",
        )),
    }
}

#[derive(Debug)]
struct GeneratedFile {
    path: PathBuf,
    contents: Vec<u8>,
    mode: u32,
}

fn dockerfile_outputs(project: &Project) -> Vec<GeneratedFile> {
    let lock_exists = project.lock.is_file();
    let install = if lock_exists {
        "pixi install --locked"
    } else {
        "pixi install"
    };
    let mut copy_sources = vec![
        project
            .manifest
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    ];
    if lock_exists {
        copy_sources.push("pixi.lock".to_owned());
    }
    if let Ok(entries) = fs::read_dir(&project.root) {
        let mut optional: Vec<_> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_str()?;
                if (name.starts_with("README") || name.starts_with("LICENSE"))
                    && !name.chars().any(char::is_whitespace)
                {
                    Some(name.to_owned())
                } else {
                    None
                }
            })
            .collect();
        optional.sort();
        copy_sources.extend(optional);
    }
    let copy = format!("COPY {} ./", copy_sources.join(" "));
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
    vec![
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
    ]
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

fn generate_container_files(force: bool, outputs: Vec<GeneratedFile>) -> AppResult<String> {
    let mut created_directories = Vec::new();
    for output in &outputs {
        let parent = output.path.parent().ok_or_else(|| {
            AppError::new(
                ErrorKind::User,
                format!("generated path has no parent: {}", output.path.display()),
            )
        })?;
        if !parent.exists() {
            ensure_owned_directory(parent).map_err(AppError::from)?;
            created_directories.push(parent.to_path_buf());
        }
        validate_owned_directory(parent).map_err(AppError::from)?;
    }

    for output in &outputs {
        match fs::symlink_metadata(&output.path) {
            Ok(metadata) if metadata.is_file() => {
                validate_owned_regular_file(&output.path).map_err(AppError::from)?;
                let current = fs::read(&output.path).map_err(|error| {
                    AppError::new(
                        ErrorKind::System,
                        format!("could not read {}: {error}", output.path.display()),
                    )
                })?;
                if !force && current != output.contents {
                    cleanup_created_directories(&created_directories);
                    return Err(AppError::new(
                        ErrorKind::User,
                        format!(
                            "refusing to overwrite existing file: {} (use --force)",
                            output.path.display()
                        ),
                    ));
                }
            }
            Ok(_) => {
                cleanup_created_directories(&created_directories);
                return Err(AppError::new(
                    ErrorKind::User,
                    format!(
                        "refusing to replace unsafe generated path: {}",
                        output.path.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                cleanup_created_directories(&created_directories);
                return Err(AppError::new(
                    ErrorKind::System,
                    format!("could not inspect {}: {error}", output.path.display()),
                ));
            }
        }
    }
    let writes: Vec<_> = outputs
        .iter()
        .filter_map(|output| {
            if fs::read(&output.path).ok().as_deref() == Some(output.contents.as_slice()) {
                None
            } else {
                Some(AtomicWrite::new(
                    &output.path,
                    &output.contents,
                    output.mode,
                ))
            }
        })
        .collect();
    if let Err(error) = atomic_write_many(&writes) {
        cleanup_created_directories(&created_directories);
        return Err(AppError::from(error));
    }
    let kind = if outputs
        .iter()
        .any(|output| output.path.ends_with("devcontainer.json"))
    {
        "DevContainer"
    } else {
        "Dockerfile"
    };
    Ok(format!("Generated {kind} {} file(s)", outputs.len()))
}

fn cleanup_created_directories(directories: &[PathBuf]) {
    for directory in directories.iter().rev() {
        let _ = fs::remove_dir(directory);
    }
}

fn activation_for_project(project: &Project, state: &eden_core::state::State) -> AppResult<String> {
    let runtime = environment_from_state(state);
    let exports = crate::runtime::activation_exports(&runtime)?;
    Ok(format!(
        "{exports}\
watch_file {manifest}\n\
if [ ! -f {lock} ]; then\n\
  log_error 'pixi.lock is missing; run `pixi lock`, then `direnv allow` manually'\n\
  return 1\n\
fi\n\
watch_file {lock}\n\
layout pixi\n",
        manifest = shell_quote(project.manifest.as_os_str()),
        lock = shell_quote(project.lock.as_os_str())
    ))
}

fn discover_project(start: &Path) -> AppResult<Project> {
    let mut directory = validate_owned_directory(start).map_err(AppError::from)?;
    loop {
        let pixi_manifest = directory.join("pixi.toml");
        if pixi_manifest.exists() || fs::symlink_metadata(&pixi_manifest).is_ok() {
            validate_manifest(&pixi_manifest, ManifestKind::Pixi)?;
            validate_optional_lock(&directory.join("pixi.lock"))?;
            return Ok(Project {
                root: directory.clone(),
                lock: directory.join("pixi.lock"),
                manifest: pixi_manifest,
            });
        }
        let pyproject = directory.join("pyproject.toml");
        if pyproject.exists() || fs::symlink_metadata(&pyproject).is_ok() {
            validate_manifest(&pyproject, ManifestKind::Pyproject)?;
            validate_optional_lock(&directory.join("pixi.lock"))?;
            return Ok(Project {
                root: directory.clone(),
                lock: directory.join("pixi.lock"),
                manifest: pyproject,
            });
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        directory = parent.to_path_buf();
    }
    Err(AppError::new(
        ErrorKind::User,
        format!(
            "no pixi.toml or pyproject.toml found at or above {}",
            start.display()
        ),
    ))
}

fn validate_optional_lock(path: &Path) -> AppResult {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => validate_owned_regular_file(path)
            .map(|_| ())
            .map_err(AppError::from),
        Ok(_) => Err(AppError::new(
            ErrorKind::User,
            format!("unsafe pixi.lock path: {}", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppError::new(
            ErrorKind::System,
            format!("could not inspect {}: {error}", path.display()),
        )),
    }
}

#[derive(Debug, Clone, Copy)]
enum ManifestKind {
    Pixi,
    Pyproject,
}

fn validate_manifest(path: &Path, kind: ManifestKind) -> AppResult {
    validate_owned_regular_file(path).map_err(AppError::from)?;
    let contents = fs::read_to_string(path).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not read {}: {error}", path.display()),
        )
    })?;
    let value: Value = toml::from_str(&contents).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!(
                "malformed Pixi project definition {}: {error}",
                path.display()
            ),
        )
    })?;
    let supported = match kind {
        ManifestKind::Pixi => {
            value.get("workspace").is_some_and(Value::is_table)
                || value.get("project").is_some_and(Value::is_table)
        }
        ManifestKind::Pyproject => value
            .get("tool")
            .and_then(Value::as_table)
            .and_then(|tool| tool.get("pixi"))
            .and_then(Value::as_table)
            .and_then(|pixi| pixi.get("workspace"))
            .is_some_and(Value::is_table),
    };
    if !supported {
        return Err(AppError::new(
            ErrorKind::User,
            format!("unsupported Pixi project definition: {}", path.display()),
        ));
    }
    Ok(())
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
    use eden_core::safe_fs::current_uid;
    use eden_core::state::{Artifact, HomeMode, ReleaseMetadata, STATE_VERSION, State};
    use eden_test_support::TestContext;
    use std::process::Command;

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
    fn generates_then_updates_only_the_managed_block() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("project")).unwrap();
        std::fs::write(root.join("pixi.toml"), "[workspace]\nname = \"sample\"\n").unwrap();

        generate_direnv_from(&root).unwrap();
        let envrc = root.join(".envrc");
        let first = std::fs::read_to_string(&envrc).unwrap();
        std::fs::write(&envrc, format!("user-prefix\n{first}user-suffix\n")).unwrap();
        generate_direnv_from(&root).unwrap();
        let second = std::fs::read_to_string(&envrc).unwrap();

        assert_eq!(second.matches(BLOCK_BEGIN).count(), 1);
        assert_eq!(second, format!("user-prefix\n{first}user-suffix\n"));
        assert!(!root.join(".envrc.bak").exists());
        generate_direnv_from(&root).unwrap();
        assert!(!root.join(".envrc.bak").exists());
        assert!(
            Command::new("bash")
                .args(["-n", envrc.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn activation_watches_manifest_and_lock_and_fails_without_lock() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("project")).unwrap();
        std::fs::write(root.join("pixi.toml"), "[workspace]\nname = \"sample\"\n").unwrap();
        let project = discover_project(&root).unwrap();
        let pixi_home = context.root().join("pixi");
        std::fs::create_dir_all(pixi_home.join("bin")).unwrap();
        let artifact = |path: PathBuf| Artifact {
            path,
            sha256: "0".repeat(64),
            owner_uid: current_uid(),
        };
        let state = State {
            state_version: STATE_VERSION,
            machine_id: "test-machine".to_owned(),
            home_mode: HomeMode::Local,
            account_home: context.home().to_path_buf(),
            local_home: context.home().to_path_buf(),
            data_dir: context.root().join("data"),
            config_dir: context.root().join("config"),
            state_dir: context.root().join("state"),
            pixi_home: pixi_home.clone(),
            binary: artifact(context.root().join("pixi-eden")),
            launcher: artifact(context.root().join("launcher/pixi-eden")),
            runtime_artifact: artifact(context.root().join("runtime")),
            pixi: artifact(pixi_home.join("bin/pixi")),
            direnv: artifact(pixi_home.join("bin/direnv")),
            generation: 1,
            release: Some(ReleaseMetadata {
                shared_release_version: None,
                local_payload_version: "0.10.0".to_owned(),
            }),
            managed_roots: vec![context.root().to_path_buf()],
        };

        let activation = activation_for_project(&project, &state).unwrap();

        assert!(activation.contains("watch_file"));
        assert!(activation.contains("pixi.toml"));
        assert!(activation.contains("pixi.lock"));
        for name in [
            "HOME",
            "PIXI_HOME",
            "PIXI_CACHE_DIR",
            "PIXI_NO_PATH_UPDATE",
            "PIXI_EDEN_ACTIVE_RUNTIME",
            "PIXI_EDEN_STATE_FILE",
            "PIXI_EDEN_MACHINE_ID",
        ] {
            assert!(activation.contains(&format!("export {name}=")));
        }
        assert!(activation.contains("return 1"));
        assert!(activation.contains("layout pixi"));
        assert!(
            Command::new("bash")
                .args(["-n"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(activation.as_bytes())?;
                    child.wait()
                })
                .unwrap()
                .success()
        );
    }

    #[test]
    fn dockerfile_generation_protects_existing_files_and_backs_up_with_force() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("docker-project")).unwrap();
        std::fs::write(root.join("pixi.toml"), "[workspace]\nname = \"sample\"\n").unwrap();
        let project = discover_project(&root).unwrap();

        generate_container_files(false, dockerfile_outputs(&project)).unwrap();
        std::fs::write(root.join("Dockerfile"), b"user Dockerfile\n").unwrap();
        assert!(generate_container_files(false, dockerfile_outputs(&project)).is_err());
        generate_container_files(true, dockerfile_outputs(&project)).unwrap();

        assert_eq!(
            std::fs::read(root.join("Dockerfile.bak")).unwrap(),
            b"user Dockerfile\n"
        );
        assert!(
            std::fs::read_to_string(root.join("Dockerfile"))
                .unwrap()
                .contains("ghcr.io/prefix-dev/pixi:${PIXI_VERSION}-trixie")
        );
        assert!(
            std::fs::read_to_string(root.join("Dockerfile"))
                .unwrap()
                .contains("mindepth 3 -maxdepth 3")
        );
        assert!(
            std::fs::read_to_string(root.join("Dockerfile"))
                .unwrap()
                .contains("mkdir -p \"$environment_prefix/bin\"")
        );
        assert!(
            !std::fs::read_to_string(root.join("Dockerfile"))
                .unwrap()
                .contains("pixi.loc[k]")
        );
        assert!(!root.join(".dockerignore.bak").exists());
    }

    #[test]
    fn devcontainer_generates_executable_post_create_and_all_files() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("dev-project")).unwrap();
        std::fs::write(root.join("pixi.toml"), "[workspace]\nname = \"sample\"\n").unwrap();
        let project = discover_project(&root).unwrap();

        generate_container_files(false, devcontainer_outputs(&project)).unwrap();

        let devcontainer = root.join(".devcontainer");
        for name in [
            "Dockerfile",
            "devcontainer.json",
            "compose.yaml",
            "compose.override.yaml",
            ".gitignore",
            "postCreateCommand.sh",
        ] {
            assert!(devcontainer.join(name).is_file(), "missing {name}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(devcontainer.join("postCreateCommand.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0o111
            );
        }
        assert!(
            Command::new("bash")
                .arg("-n")
                .arg(devcontainer.join("postCreateCommand.sh"))
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn backup_collision_preserves_all_generated_files() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("collision")).unwrap();
        std::fs::write(root.join("pixi.toml"), "[workspace]\nname = \"sample\"\n").unwrap();
        let project = discover_project(&root).unwrap();
        std::fs::write(root.join("Dockerfile"), b"original").unwrap();
        std::fs::write(root.join(".dockerignore"), b"original ignore").unwrap();
        std::fs::write(root.join("Dockerfile.bak"), b"backup collision").unwrap();

        assert!(generate_container_files(true, dockerfile_outputs(&project)).is_err());

        assert_eq!(std::fs::read(root.join("Dockerfile")).unwrap(), b"original");
        assert_eq!(
            std::fs::read(root.join(".dockerignore")).unwrap(),
            b"original ignore"
        );
    }
}
