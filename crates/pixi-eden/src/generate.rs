use crate::dependencies::{DIRENV_VERSION, PIXI_VERSION};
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
use std::path::{Component, Path, PathBuf};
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
            let outputs = dockerfile_outputs(&project)?;
            write_files("Dockerfile", &project, &outputs, args.force)
        }
        GenerateFormat::Devcontainer => {
            let outputs = devcontainer_outputs(&project)?;
            write_files("DevContainer", &project, &outputs, args.force)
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
    let copy = if !local_paths(&read_manifest(&project.manifest)?).is_empty() {
        // Pixi reads local packages and `find-links` directories while it installs.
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
        copy_line(sources)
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
            contents: dockerignore(project)?.into_bytes(),
            mode: 0o644,
        },
    ])
}

/// Build the `COPY` instruction that puts the named files into the working directory.
fn copy_line(mut sources: Vec<String>) -> String {
    let is_plain = |name: &String| {
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
    };
    if sources.iter().all(is_plain) {
        return format!("COPY {} ./", sources.join(" "));
    }
    for source in &mut sources {
        *source = copy_source(source);
    }
    sources.push("./".to_owned());
    // Only the JSON form can hold spaces.
    format!(
        "COPY [{}]",
        sources
            .into_iter()
            .map(|source| serde_json::Value::String(source).to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Spell a file name so that `COPY` takes it as that file.
fn copy_source(name: &str) -> String {
    if has_glob_characters(name) {
        // BuildKit reads backslash escapes and brackets differently while it selects the build
        // context and while it copies. `?` means the same to both.
        return as_pattern(name);
    }
    // Docker expands variables and removes quotes, also in the JSON form.
    let mut source = String::new();
    for c in name.chars() {
        if "$\"'".contains(c) {
            source.push('\\');
        }
        source.push(c);
    }
    source
}

fn has_glob_characters(name: &str) -> bool {
    name.contains(['*', '?', '[', '\\'])
}

/// Replace everything that could be pattern or expansion syntax with `?`.
fn as_pattern(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || " ._-/".contains(c) {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// The template, plus exceptions for local paths that its `dist/` rule would leave out.
fn dockerignore(project: &Project) -> AppResult<String> {
    let mut contents = DOCKERIGNORE_TEMPLATE.to_owned();
    let mut kept: Vec<_> = local_paths(&read_manifest(&project.manifest)?)
        .iter()
        .map(|path| {
            Path::new(path)
                .components()
                .filter(|part| *part != Component::CurDir)
                .collect::<PathBuf>()
        })
        .filter(|path| path.starts_with("dist"))
        .filter_map(|path| path.to_str().map(str::to_owned))
        .map(|path| {
            if has_glob_characters(&path) {
                as_pattern(&path)
            } else {
                path
            }
        })
        .collect();
    kept.sort();
    kept.dedup();
    if !kept.is_empty() {
        contents
            .push_str("\n# Local packages and `find-links` paths that the manifest refers to.\n");
        for path in kept {
            contents.push_str(&format!("!{path}\n"));
        }
    }
    Ok(contents)
}

/// List the README and license files that package builds commonly refer to.
fn package_metadata_files(root: &Path) -> AppResult<Vec<String>> {
    let mut names: Vec<_> = fs::read_dir(root)
        .map_err(|error| inspect_error(root, error))?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("README") || name.starts_with("LICENSE"))
        // A Dockerfile instruction cannot hold a line break.
        .filter(|name| !name.contains(char::is_control))
        .collect();
    names.sort();
    Ok(names)
}

/// The paths of local packages and `find-links` entries, anywhere in the manifest.
fn local_paths(value: &Value) -> Vec<&str> {
    let Some(table) = value.as_table() else {
        return Vec::new();
    };
    let path = |entry| Value::get(entry, "path").and_then(Value::as_str);
    let mut paths = Vec::new();
    for (key, value) in table {
        if key.ends_with("dependencies") {
            if let Some(dependencies) = value.as_table() {
                paths.extend(dependencies.values().filter_map(path));
            }
        } else if key == "find-links" {
            if let Some(links) = value.as_array() {
                paths.extend(links.iter().filter_map(path));
            }
        }
        paths.extend(local_paths(value));
    }
    paths
}

fn devcontainer_outputs(project: &Project) -> AppResult<Vec<GeneratedFile>> {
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
    let mut outputs = vec![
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
            contents: dockerignore(project)?.into_bytes(),
            mode: 0o644,
        },
    ];
    // The override belongs to the user, so it is only created, never replaced.
    let personal = devcontainer.join("compose.override.yaml");
    if !path_is_occupied(&personal) {
        outputs.push(GeneratedFile {
            path: personal,
            contents: COMPOSE_OVERRIDE_TEMPLATE.as_bytes().to_vec(),
            mode: 0o644,
        });
    }
    Ok(outputs)
}

/// Write every file or none, keeping one backup of each replaced file.
fn write_files(
    kind: &str,
    project: &Project,
    outputs: &[GeneratedFile],
    force: bool,
) -> AppResult<String> {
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
    Ok(format!(
        "Generated {} {kind} file(s) in {}",
        writes.len(),
        project.root.display()
    ))
}

fn direnv_activation(project: &Project, state: &State) -> String {
    // direnv ignores what a .envrc returns, and `direnv exec` would run its command without the
    // project environment, so a failed check exits. Every check comes before the exports.
    format!(
        "watch_file {manifest}\n\
watch_file {lock}\n\
if ! declare -F layout_pixi >/dev/null; then\n\
  log_error 'this direnv has no `layout pixi`; use direnv {DIRENV_VERSION} of the PixiEden runtime (`pixi-eden hook` or `pixi-eden shell`)'\n\
  exit 1\n\
fi\n\
if [ ! -f {lock} ]; then\n\
  log_error 'pixi.lock is missing; run `pixi lock`, then `direnv allow`'\n\
  exit 1\n\
fi\n\
{exports}\
layout pixi\n",
        exports = activation_exports(state),
        manifest = shell_quote(project.manifest.as_os_str()),
        lock = shell_quote(project.lock.as_os_str())
    )
}

/// Find the workspace as Pixi does. `pixi.toml` takes precedence over `pyproject.toml`, and the
/// search continues upwards past a `pyproject.toml` without `[tool.pixi]` and past a package that
/// is not itself a workspace.
fn discover_project(start: &Path) -> AppResult<Project> {
    let start = validate_owned_directory(start)?;
    let mut passed = None;
    for root in start.ancestors() {
        let Some(manifest) = ["pixi.toml", "pyproject.toml"]
            .map(|name| root.join(name))
            .into_iter()
            .find(|manifest| path_is_occupied(manifest))
        else {
            continue;
        };
        let value = read_manifest(&manifest)?;
        let definition = if manifest.ends_with("pixi.toml") {
            Some(&value)
        } else {
            value.get("tool").and_then(|tool| tool.get("pixi"))
        };
        let has_table = |key| {
            definition.is_some_and(|definition| definition.get(key).is_some_and(Value::is_table))
        };
        if !has_table("workspace") && !has_table("project") {
            if definition.is_some() && !has_table("package") {
                return Err(AppError::new(
                    ErrorKind::User,
                    format!("{} does not define a Pixi workspace", manifest.display()),
                ));
            }
            passed.get_or_insert(manifest);
            continue;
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
    let message = match passed {
        Some(manifest) => format!(
            "{} does not define a Pixi workspace, and no directory above it does",
            manifest.display()
        ),
        None => format!(
            "no pixi.toml or pyproject.toml found at or above {}",
            start.display()
        ),
    };
    Err(AppError::new(ErrorKind::User, message))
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
  exit 1\n\
fi\n\
activation=\"$(pixi-eden generate direnv --print-envrc)\" || exit 1\n\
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

        for expected in [
            activation_exports(&fixture.state),
            format!("watch_file '{}'", project.manifest.display()),
            format!("watch_file '{}'", project.lock.display()),
            "exit 1".to_owned(),
            "layout pixi".to_owned(),
        ] {
            assert!(activation.contains(&expected));
        }
        assert!(is_valid_bash(
            &fixture.context.write_fixture("activation", &activation)
        ));
    }

    #[test]
    fn a_failing_activation_exports_nothing() {
        let fixture = Fixture::new();
        let project = project(&fixture.context, MANIFEST);
        let activation = fixture
            .context
            .write_fixture("activation", &direnv_activation(&project, &fixture.state));
        // Stand-ins for the direnv stdlib, where `layout NAME` calls `layout_NAME`.
        let stubs = "watch_file() { echo \"watch $1\"; }\n\
log_error() { echo \"$*\" >&2; }\n\
layout() { \"layout_$1\"; }\n";
        let evaluate = |layout: &str| {
            // Like direnv, this dumps the environment in a trap and ignores what sourcing returns.
            let script = format!(
                "{stubs}{layout}\nreport() {{ echo \"status $?\"; echo \"home $HOME\"; \
echo \"runtime ${{PIXI_EDEN_ACTIVE_RUNTIME-unset}}\"; }}\ntrap report EXIT\n. \"$1\"\ntrue\n"
            );
            let output = Command::new("bash")
                .args(["-c", &script, "bash"])
                .arg(&activation)
                .env("HOME", "/original")
                .env_remove("PIXI_EDEN_ACTIVE_RUNTIME")
                .output()
                .unwrap();
            (
                String::from_utf8(output.stdout).unwrap(),
                String::from_utf8(output.stderr).unwrap(),
            )
        };
        let watches = format!(
            "watch {}\nwatch {}\n",
            project.manifest.display(),
            project.lock.display()
        );
        let untouched = format!("{watches}status 1\nhome /original\nruntime unset\n");
        let defined = "layout_pixi() { echo layout; }";

        fs::write(&project.lock, b"").unwrap();
        let (stdout, stderr) = evaluate("");
        assert_eq!(stdout, untouched);
        assert!(stderr.contains("no `layout pixi`"), "{stderr}");

        let (stdout, stderr) = evaluate(defined);
        assert!(stdout.starts_with(&format!("{watches}layout\nstatus 0\n")));
        assert!(!stdout.contains("home /original\n") && !stdout.contains("runtime unset"));
        assert_eq!(stderr, "");

        fs::remove_file(&project.lock).unwrap();
        let (stdout, stderr) = evaluate(defined);
        assert_eq!(stdout, untouched);
        assert!(stderr.contains("pixi.lock is missing"), "{stderr}");
    }

    #[test]
    fn existing_files_are_replaced_only_by_force_and_backed_up_once() {
        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        let dockerfile = project.root.join("Dockerfile");
        let write = |force| {
            let outputs = dockerfile_outputs(&project).unwrap();
            write_files("Dockerfile", &project, &outputs, force)
        };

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

    fn write_devcontainer(project: &Project, force: bool) -> AppResult<String> {
        let outputs = devcontainer_outputs(project).unwrap();
        write_files("DevContainer", project, &outputs, force)
    }

    #[test]
    fn a_refused_generation_creates_no_directory() {
        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        fs::write(project.root.join(".dockerignore"), b"mine").unwrap();
        assert!(write_devcontainer(&project, false).is_err());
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
        write_devcontainer(&project, false).unwrap();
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
        // Docker would create a missing mount point on the host as root.
        let pixi = project.root.join(".pixi");
        assert!(pixi.is_dir());
        fs::remove_dir(&pixi).unwrap();
        assert_eq!(run(), "services: {}\n");
        assert!(pixi.is_dir());
    }

    #[test]
    fn a_member_package_belongs_to_the_workspace_above() {
        let context = TestContext::new();
        let root = ensure_owned_directory(&context.root().join("project")).unwrap();
        let member = ensure_owned_directory(&root.join("member")).unwrap();
        for (name, contents) in [
            ("pixi.toml", "[package]\nname = \"member\"\n"),
            ("pyproject.toml", "[tool.pixi.package]\nname = \"member\"\n"),
            ("pyproject.toml", "[project]\nname = \"member\"\n"),
        ] {
            fs::write(member.join(name), contents).unwrap();
            let alone = discover_project(&member).unwrap_err().to_string();
            assert!(alone.contains("no directory above"), "{alone}");

            fs::write(root.join("pixi.toml"), MANIFEST).unwrap();
            let project = discover_project(&member).unwrap();
            assert_eq!(project.manifest, root.join("pixi.toml"), "{contents}");
            let message =
                write_files("Dockerfile", &project, &[], false).expect("nothing to write");
            assert!(message.ends_with(&format!(" in {}", root.display())));

            fs::remove_file(root.join("pixi.toml")).unwrap();
            fs::remove_file(member.join(name)).unwrap();
        }
        // Pixi rejects such a manifest instead of looking further.
        fs::write(root.join("pixi.toml"), MANIFEST).unwrap();
        fs::write(member.join("pixi.toml"), "[dependencies]\n").unwrap();
        assert!(discover_project(&member).is_err());
    }

    #[test]
    fn force_keeps_the_personal_override() {
        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        write_devcontainer(&project, false).unwrap();
        let directory = project.root.join(".devcontainer");
        let personal = directory.join("compose.override.yaml");
        fs::write(&personal, b"mine").unwrap();

        write_devcontainer(&project, false).unwrap();
        fs::write(directory.join("compose.yaml"), b"old").unwrap();
        write_devcontainer(&project, true).unwrap();

        assert_eq!(fs::read(&personal).unwrap(), b"mine");
        assert!(!directory.join("compose.override.yaml.bak").exists());
    }

    #[test]
    fn local_find_links_are_part_of_the_build_context() {
        let context = TestContext::new();
        for local in [
            "[pypi-options]\nfind-links = [{ path = \"./wheels\" }]\n",
            "[feature.dev.pypi-options]\nfind-links = [{ path = \"wheels\" }]\n",
        ] {
            let project = project(&context, &format!("{MANIFEST}{local}"));
            assert!(dockerfile(&project).contains("\nCOPY . .\n"), "{local}");
            assert_eq!(dockerignore(&project).unwrap(), DOCKERIGNORE_TEMPLATE);
        }
        let remote =
            "[pypi-options]\nfind-links = [{ url = \"https://example.invalid/simple\" }]\n";
        let sample = project(&context, &format!("{MANIFEST}{remote}"));
        assert!(!dockerfile(&sample).contains("\nCOPY . .\n"));

        let ignored = "[pypi-options]\nfind-links = [{ path = \"./dist/wheels\" }]\n";
        let project = project(&context, &format!("{MANIFEST}{ignored}"));
        assert!(
            dockerignore(&project)
                .unwrap()
                .ends_with("\n!dist/wheels\n")
        );
        // Both formats write the same file, so neither refuses to follow the other.
        write_devcontainer(&project, false).unwrap();
        let outputs = dockerfile_outputs(&project).unwrap();
        write_files("Dockerfile", &project, &outputs, false).unwrap();
    }

    #[test]
    fn the_dockerfile_accepts_a_setuptools_scm_version() {
        let context = TestContext::new();
        let dockerfile = dockerfile(&project(&context, MANIFEST));
        let builder = dockerfile.split(" AS runner").next().unwrap();
        assert!(builder.contains("\nARG SETUPTOOLS_SCM_PRETEND_VERSION\n"));
    }

    #[test]
    fn copied_file_names_are_escaped() {
        let copy = |name: &str| copy_line(vec!["pixi.toml".to_owned(), name.to_owned()]);
        assert_eq!(copy("README.md"), "COPY pixi.toml README.md ./");
        for (name, source) in [
            ("README a b", "README a b"),
            ("README$X.md", r"README\$X.md"),
            ("README ${X}", r"README \${X}"),
            (r#"README "q" 'r'"#, r#"README \"q\" \'r\'"#),
            (r"README a\b", "README a?b"),
            ("README [1].md", "README ?1?.md"),
            ("LICENSE*?$", "LICENSE???"),
        ] {
            let line = copy(name);
            let arguments: Vec<String> =
                serde_json::from_str(line.strip_prefix("COPY ").unwrap()).unwrap();
            assert_eq!(arguments, ["pixi.toml", source, "./"], "{name}");
        }

        let context = TestContext::new();
        let project = project(&context, MANIFEST);
        fs::write(project.root.join("README a b.md"), b"").unwrap();
        assert!(dockerfile(&project).contains(r#"COPY ["pixi.toml", "README a b.md", "./"]"#));
    }
}
