use crate::runtime::{environment_from_state, shell_quote, state_from_environment};
use eden_core::atomic::{AtomicWrite, atomic_write};
use eden_core::safe_fs::{validate_owned_directory, validate_owned_regular_file};
use eden_core::{AppError, AppResult, ErrorKind};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use toml::Value;

const BLOCK_BEGIN: &str = "# >>> pixi-eden managed direnv >>>";
const BLOCK_END: &str = "# <<< pixi-eden managed direnv <<<";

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
    atomic_write(AtomicWrite::new(&envrc_path, contents.as_bytes(), 0o600))
        .map_err(AppError::from)?;
    if !project.lock.exists() {
        eprintln!(
            "[pixi-eden] WARN pixi.lock is missing; run `pixi lock`, then run `direnv allow` manually"
        );
    }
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

fn activation_for_project(project: &Project, state: &eden_core::state::State) -> AppResult<String> {
    let runtime = environment_from_state(state);
    let path = runtime
        .values
        .get(OsStr::new("PATH"))
        .ok_or_else(|| AppError::new(ErrorKind::System, "validated runtime PATH is unavailable"))?;
    Ok(format!(
        "export PATH={path}\n\
watch_file {manifest}\n\
if [ ! -f {lock} ]; then\n\
  log_error 'pixi.lock is missing; run `pixi lock`, then `direnv allow` manually'\n\
  return 1\n\
fi\n\
watch_file {lock}\n\
layout pixi\n",
        path = shell_quote(path),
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
            return Ok(Project {
                root: directory.clone(),
                lock: directory.join("pixi.lock"),
                manifest: pixi_manifest,
            });
        }
        let pyproject = directory.join("pyproject.toml");
        if pyproject.exists() || fs::symlink_metadata(&pyproject).is_ok() {
            validate_manifest(&pyproject, ManifestKind::Pyproject)?;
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
    use eden_core::safe_fs::ensure_owned_directory;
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
}
