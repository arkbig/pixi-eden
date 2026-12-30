use crate::chezmoi::{ApplyFailureKind, Chezmoi};
use eden_core::apply_scope;
use eden_core::atomic::{AtomicWrite, atomic_write};
use eden_core::environment::{account_home, environment_directory};
use eden_core::lock::{LockKind, ShortLock};
use eden_core::prompt::resolve_local_home;
use eden_core::safe_fs::{
    ensure_owned_directory, path_is_occupied, read_owned_file, try_path_is_occupied,
    validate_absolute_path, validate_nfs_local_home, validate_owned_directory,
    validate_owned_regular_file,
};
use eden_core::{AppError, AppResult, ErrorKind, finish_with, print_stdout};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const INIT_STATE_VERSION: u32 = 1;
const SOURCE_STAGE_PREFIX: &str = ".source-stage-";
const ABANDONED_STAGE_AGE: Duration = Duration::from_secs(60 * 60);
const SHELL_FILES: [&str; 8] = [
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".bash_logout",
    ".zshrc",
    ".zprofile",
    ".zlogin",
    ".zlogout",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitState {
    pub state_version: u32,
    pub account_home: PathBuf,
    pub local_home: PathBuf,
    pub source: PathBuf,
    pub persistent_state: PathBuf,
    pub cache: PathBuf,
}

/// Machine-local paths owned by eden-home.
struct LocalPaths {
    state_root: PathBuf,
    cache: PathBuf,
}

impl LocalPaths {
    fn new(local_home: &Path) -> Self {
        Self {
            state_root: local_home.join(".local/state/eden-home"),
            cache: local_home.join(".cache/eden-home"),
        }
    }

    fn state_file(&self) -> PathBuf {
        self.state_root.join("init.json")
    }

    fn persistent_state(&self) -> PathBuf {
        self.state_root.join("chezmoistate.boltdb")
    }

    fn init_lock(&self) -> PathBuf {
        self.state_root.join(".init.lock")
    }

    fn apply_lock(&self) -> PathBuf {
        self.state_root.join(".apply.lock")
    }
}

pub fn init_from_environment(local_home: &Path) -> AppResult<String> {
    let account_home = account_home()?;
    let xdg_data_home = environment_directory("XDG_DATA_HOME", account_home.join(".local/share"))?;
    let local_home = resolve_local_home(crate::PROGRAM, &account_home, local_home, true)?;
    init(&account_home, &xdg_data_home, &local_home)
}

pub fn init(account_home: &Path, xdg_data_home: &Path, local_home: &Path) -> AppResult<String> {
    let account_home = validate_owned_directory(account_home)?;
    let local_home = validate_nfs_local_home(&account_home, local_home)?;
    let xdg_data_home = ensure_owned_directory(xdg_data_home)?;
    let paths = LocalPaths::new(&local_home);
    ensure_owned_directory(&paths.state_root)?;
    ensure_owned_directory(&paths.cache)?;
    let lock = ShortLock::acquire(&paths.init_lock(), LockKind::Registry)?;
    let result = init_locked(
        account_home,
        &xdg_data_home.join("eden-home"),
        local_home,
        &paths,
    );
    finish_with(result, lock.release(), "init lock release")
}

fn init_locked(
    account_home: PathBuf,
    management_root: &Path,
    local_home: PathBuf,
    paths: &LocalPaths,
) -> AppResult<String> {
    let state_file = paths.state_file();
    let state = InitState {
        state_version: INIT_STATE_VERSION,
        account_home,
        local_home,
        source: management_root.join("source"),
        persistent_state: paths.persistent_state(),
        cache: paths.cache.clone(),
    };
    let was_initialized = path_is_occupied(&state_file);
    if was_initialized {
        validate_state_identity(&load_state(&state_file)?, &state)?;
    }
    if was_initialized && path_is_occupied(&state.source) {
        validate_owned_directory(&state.source)?;
        return Ok(format!(
            "eden-home is already initialized for {}",
            state.local_home.display()
        ));
    }

    let seeded = seed_source(&state.account_home, management_root, &state.source)?;
    let message = match &seeded {
        Some(files) => format!(
            "eden-home initialized for {} ({} files seeded into {})",
            state.local_home.display(),
            files.len(),
            state.source.display()
        ),
        None => format!(
            "eden-home initialized using the existing source at {}",
            state.source.display()
        ),
    };
    let serialized = serde_json::to_vec_pretty(&state).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode eden-home state: {error}"),
        )
    })?;
    atomic_write(AtomicWrite::new(&state_file, &serialized, 0o600))?;
    Ok(message)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyResultRecord {
    result_version: u32,
    outcome: String,
    exit_code: i32,
}

pub fn apply_from_environment(
    local_home_override: Option<&Path>,
    result_file: Option<&Path>,
    force: bool,
    dry_run: bool,
) -> AppResult<String> {
    if let Some(path) = result_file {
        validate_result_file_path(path)?;
    }
    let local_home = match local_home_override {
        Some(path) => path.to_path_buf(),
        None => match account_home() {
            Ok(path) => path,
            Err(error) => {
                record_apply_result(result_file, "safety-failure", error.exit_code())?;
                return Err(error);
            }
        },
    };
    let local_home = match validate_owned_directory(&local_home).map_err(AppError::from) {
        Ok(path) => path,
        Err(error) => {
            record_apply_result(result_file, "safety-failure", error.exit_code())?;
            return Err(error);
        }
    };
    let state_file = LocalPaths::new(&local_home).state_file();
    let state = match load_state(&state_file) {
        Ok(state) => state,
        Err(error) => {
            record_apply_result(result_file, "safety-failure", error.exit_code())?;
            return Err(error);
        }
    };
    if let Err(error) = validate_apply_state(&state, &local_home) {
        record_apply_result(result_file, "safety-failure", error.exit_code())?;
        return Err(error);
    }
    apply_with_chezmoi(
        &state,
        &local_home,
        &Chezmoi::from_path(),
        result_file,
        force,
        dry_run,
    )
}

fn apply_with_chezmoi(
    state: &InitState,
    local_home: &Path,
    chezmoi: &Chezmoi,
    result_file: Option<&Path>,
    force: bool,
    dry_run: bool,
) -> AppResult<String> {
    let usable = validate_apply_state(state, local_home).and_then(|()| {
        if apply_scope::is_inside(local_home) {
            // Waiting for the lock would only end once that apply gave up on this script.
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "an apply to {} is running this command; a script of an apply cannot apply again",
                    local_home.display()
                ),
            ));
        }
        if !dry_run {
            ensure_owned_directory(&state.cache)?;
        }
        Ok(())
    });
    if let Err(error) = usable {
        record_apply_result(result_file, "safety-failure", error.exit_code())?;
        return Err(error);
    }
    let lock_path = LocalPaths::new(local_home).apply_lock();
    // Concurrent shells wait for each other instead of failing to start.
    let lock = match ShortLock::acquire(&lock_path, LockKind::Apply) {
        Ok(lock) => lock,
        Err(error) => {
            let error = AppError::from(error);
            record_apply_result(result_file, "safety-failure", error.exit_code())?;
            return Err(error);
        }
    };
    let applied = chezmoi.apply(state, force, dry_run);
    let released = lock.release();
    let outcome = match (&applied, &released) {
        (Ok(_), Ok(())) => "applied",
        (Ok(_), Err(_)) => "safety-failure",
        (Err((ApplyFailureKind::Conflict, _)), Ok(())) => "conflict",
        (Err(_), _) => "external-failure",
    };
    let result = finish_with(
        applied.map_err(|(_, error)| error),
        released,
        "apply lock release",
    );
    let exit_code = result.as_ref().map_or_else(AppError::exit_code, |_| 0);
    record_apply_result(result_file, outcome, exit_code)?;
    let preview = result?;
    print_stdout(&preview)?;
    Ok(if dry_run {
        "eden-home apply dry-run completed".to_owned()
    } else {
        "eden-home apply completed".to_owned()
    })
}

fn validate_result_file_path(path: &Path) -> AppResult {
    validate_absolute_path(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| AppError::usage("result file path must have a parent directory"))?;
    validate_owned_directory(parent)?;
    Ok(())
}

fn record_apply_result(path: Option<&Path>, outcome: &str, exit_code: i32) -> AppResult {
    let Some(path) = path else {
        return Ok(());
    };
    validate_result_file_path(path)?;
    let record = ApplyResultRecord {
        result_version: 1,
        outcome: outcome.to_owned(),
        exit_code,
    };
    let serialized = serde_json::to_vec_pretty(&record).map_err(|error| {
        AppError::new(
            ErrorKind::System,
            format!("could not encode apply result: {error}"),
        )
    })?;
    atomic_write(AtomicWrite::new(path, &serialized, 0o600))?;
    Ok(())
}

pub fn status_from_environment(local_home_override: Option<&Path>) -> AppResult<String> {
    let local_home = match local_home_override {
        Some(path) => path.to_path_buf(),
        None => account_home()?,
    };
    let state_file = LocalPaths::new(&local_home).state_file();
    if !state_file.exists() {
        return Ok(format!(
            "state: uninitialized\nlocal home: {}\ninit state: missing ({})\nhint: name an initialized local home with --local-home, or run `eden-home init --local-home PATH`",
            local_home.display(),
            state_file.display()
        ));
    }
    let state = load_state(&state_file)?;
    validate_apply_state(&state, &local_home)?;
    status_for_state(&state, &local_home, &Chezmoi::from_path())
}

fn status_for_state(state: &InitState, local_home: &Path, chezmoi: &Chezmoi) -> AppResult<String> {
    validate_apply_state(state, local_home)?;
    let state_file = LocalPaths::new(local_home).state_file();
    let inspection = match chezmoi.inspect(state) {
        Ok(inspection) => inspection,
        Err(error) => {
            return Ok(format!(
                "state: initialized\naccount home: {}\nlocal home: {}\nsource: {}\ninit state: {}\npersistent state: {}\ncache: {}\nchezmoi: unavailable ({error})",
                state.account_home.display(),
                state.local_home.display(),
                state.source.display(),
                state_file.display(),
                state.persistent_state.display(),
                state.cache.display()
            ));
        }
    };
    let managed = if inspection.managed.is_empty() {
        "  (none)".to_owned()
    } else {
        inspection
            .managed
            .lines()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let changes = if inspection.changes.is_empty() {
        "  (none)".to_owned()
    } else {
        inspection
            .changes
            .lines()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    Ok(format!(
        "state: initialized\naccount home: {}\nlocal home: {}\nsource: {}\ninit state: {}\npersistent state: {}\ncache: {}\nchezmoi: {}\nmanaged files:\n{}\nchanges:\n{}",
        state.account_home.display(),
        state.local_home.display(),
        state.source.display(),
        state_file.display(),
        state.persistent_state.display(),
        state.cache.display(),
        inspection.version,
        managed,
        changes
    ))
}

fn validate_apply_state(state: &InitState, local_home: &Path) -> AppResult {
    validate_nfs_local_home(&state.account_home, local_home)?;
    if state.local_home != local_home {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "local home does not match initialization: {} != {}",
                state.local_home.display(),
                local_home.display()
            ),
        ));
    }
    if !path_is_occupied(&state.source) {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "the source {} is missing; restore it, or seed it again from the account home with `eden-home init --local-home {}`",
                state.source.display(),
                local_home.display()
            ),
        ));
    }
    validate_owned_directory(&state.source)?;
    // People clear `~/.cache`, and applying creates the directory again.
    if try_path_is_occupied(&state.cache)? {
        validate_owned_directory(&state.cache)?;
    }
    let state_parent = state
        .persistent_state
        .parent()
        .ok_or_else(|| AppError::new(ErrorKind::User, "persistent state path has no parent"))?;
    validate_owned_directory(state_parent)?;
    if state.persistent_state.exists() {
        validate_owned_regular_file(&state.persistent_state)?;
    }
    Ok(())
}

struct SeedFile {
    shell_name: &'static str,
    source_name: String,
    contents: Vec<u8>,
}

/// Create the source from the account's shell files, or return `None` when it already exists.
///
/// The source is staged completely and renamed into place, so an existing source is always one
/// that the user may have edited and is never written to.
fn seed_source(
    account_home: &Path,
    management_root: &Path,
    source: &Path,
) -> AppResult<Option<Vec<String>>> {
    if path_is_occupied(source) {
        validate_owned_directory(source)?;
        return Ok(None);
    }
    let files = read_shell_files(account_home)?;
    ensure_owned_directory(management_root)?;
    remove_abandoned_stages(management_root);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // Threads can read the same time, and must not write into the stage of each other.
    static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);
    let stage = management_root.join(format!(
        "{SOURCE_STAGE_PREFIX}{}-{stamp}-{}",
        std::process::id(),
        NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
    ));
    ensure_owned_directory(&stage)?;
    let promoted = write_stage(&stage, &files).and_then(|()| {
        // Another host sharing the account home may have promoted its source first. Renaming
        // over it fails unless it is empty, which leaves nothing to lose.
        match fs::rename(&stage, source) {
            Ok(()) => Ok(true),
            Err(_) if path_is_occupied(source) => {
                validate_owned_directory(source)?;
                Ok(false)
            }
            Err(error) => Err(system_error("create", source, error)),
        }
    });
    if !matches!(promoted, Ok(true)) {
        let _ = fs::remove_dir_all(&stage);
    }
    Ok(promoted?.then(|| {
        files
            .iter()
            .map(|file| file.shell_name.to_owned())
            .collect()
    }))
}

fn write_stage(stage: &Path, files: &[SeedFile]) -> AppResult {
    for file in files {
        let path = stage.join(&file.source_name);
        atomic_write(AtomicWrite::new(&path, &file.contents, 0o600))?;
    }
    Ok(())
}

/// Read every seed file before creating anything, so that an unsafe file changes nothing.
fn read_shell_files(account_home: &Path) -> AppResult<Vec<SeedFile>> {
    let mut files = Vec::new();
    for shell_name in SHELL_FILES {
        let path = account_home.join(shell_name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(system_error("inspect", &path, error)),
        };
        if !metadata.is_file() {
            return Err(AppError::new(
                ErrorKind::User,
                format!("unsafe shell source file type: {}", path.display()),
            ));
        }
        let contents = read_owned_file(&path)?;
        let is_private = metadata.permissions().mode() & 0o077 == 0;
        files.push(SeedFile {
            shell_name,
            source_name: source_name(shell_name, is_private, contents.is_empty()),
            contents,
        });
    }
    Ok(files)
}

/// Encode a target name and its attributes as a chezmoi source name.
///
/// Without `empty_`, chezmoi treats an empty source file as a request to delete the target.
fn source_name(shell_name: &str, is_private: bool, is_empty: bool) -> String {
    format!(
        "{}{}dot_{}",
        if is_private { "private_" } else { "" },
        if is_empty { "empty_" } else { "" },
        shell_name.trim_start_matches('.')
    )
}

/// Remove stages left by a crashed init, sparing those that another host may be writing.
fn remove_abandoned_stages(management_root: &Path) {
    let Ok(entries) = fs::read_dir(management_root) else {
        return;
    };
    for entry in entries.flatten() {
        let is_stage = entry
            .file_name()
            .to_string_lossy()
            .starts_with(SOURCE_STAGE_PREFIX);
        let is_abandoned = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                modified
                    .elapsed()
                    .is_ok_and(|elapsed| elapsed >= ABANDONED_STAGE_AGE)
            });
        if is_stage && is_abandoned {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn system_error(action: &str, path: &Path, error: io::Error) -> AppError {
    AppError::new(
        ErrorKind::System,
        format!("could not {action} {}: {error}", path.display()),
    )
}

fn load_state(path: &Path) -> AppResult<InitState> {
    if !path_is_occupied(path) {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "{} does not exist; initialize with `eden-home init --local-home PATH`, and name an initialized local home with --local-home",
                path.display()
            ),
        ));
    }
    let serialized = read_owned_file(path)?;
    let state: InitState = serde_json::from_slice(&serialized).map_err(|error| {
        AppError::new(
            ErrorKind::User,
            format!("invalid eden-home state {}: {error}", path.display()),
        )
    })?;
    if state.state_version != INIT_STATE_VERSION {
        return Err(AppError::new(
            ErrorKind::User,
            format!(
                "unsupported eden-home state version: {}",
                state.state_version
            ),
        ));
    }
    Ok(state)
}

fn validate_state_identity(saved: &InitState, expected: &InitState) -> AppResult {
    let paths = [
        (&saved.account_home, &expected.account_home, "account home"),
        (&saved.local_home, &expected.local_home, "local home"),
        (&saved.source, &expected.source, "source"),
        (
            &saved.persistent_state,
            &expected.persistent_state,
            "persistent state",
        ),
        (&saved.cache, &expected.cache, "cache"),
    ];
    for (saved, expected, label) in paths {
        if saved != expected {
            return Err(AppError::new(
                ErrorKind::User,
                format!(
                    "cannot change {label} during re-initialization: {} != {}",
                    saved.display(),
                    expected.display()
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eden_test_support::TestContext;

    fn paths(context: &TestContext) -> (PathBuf, PathBuf, PathBuf) {
        let account_home = context.home().to_path_buf();
        let xdg_data_home = context.root().join("xdg-data-init");
        let local_home = context.root().join("local-home");
        std::fs::create_dir(&local_home).unwrap();
        (account_home, xdg_data_home, local_home)
    }

    #[test]
    fn init_seeds_eight_existing_files_and_is_idempotent() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        for name in SHELL_FILES {
            std::fs::write(account_home.join(name), format!("source {name}")).unwrap();
        }

        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state_file = local_home.join(".local/state/eden-home/init.json");
        let state = load_state(&state_file).unwrap();
        assert_eq!(
            std::fs::read(state.source.join("dot_bashrc")).unwrap(),
            b"source .bashrc"
        );
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        assert_eq!(load_state(&state_file).unwrap(), state);
    }

    #[test]
    fn a_lost_source_is_seeded_again() {
        let context = TestContext::new();
        fs::write(context.home().join(".bashrc"), "echo bash").unwrap();
        let data_home = context.root().join("data");
        let local_home = context.root().join("local");
        fs::create_dir(&local_home).unwrap();
        init(context.home(), &data_home, &local_home).unwrap();
        fs::remove_dir_all(data_home.join("eden-home")).unwrap();
        let state = load_state(&LocalPaths::new(&local_home).state_file()).unwrap();
        let error = validate_apply_state(&state, &local_home).unwrap_err();
        assert!(error.message().contains("eden-home init --local-home"));

        init(context.home(), &data_home, &local_home).unwrap();

        validate_apply_state(&state, &local_home).unwrap();
        assert!(state.source.join("dot_bashrc").exists());
    }

    #[test]
    fn existing_source_is_preserved() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        let source = ensure_owned_directory(&xdg_data_home.join("eden-home/source")).unwrap();
        let marker = source.join("custom");
        std::fs::write(&marker, b"keep").unwrap();

        init(&account_home, &xdg_data_home, &local_home).unwrap();

        assert_eq!(std::fs::read(marker).unwrap(), b"keep");
        assert!(!source.join("dot_bashrc").exists());
    }

    #[test]
    fn unsafe_shell_files_are_rejected_before_anything_is_created() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        let bashrc = account_home.join(".bashrc");
        let rejected = || {
            assert!(init(&account_home, &xdg_data_home, &local_home).is_err());
            assert!(!xdg_data_home.join("eden-home").exists());
        };

        let target = context.write_fixture("target", "target");
        std::os::unix::fs::symlink(target, &bashrc).unwrap();
        rejected();

        std::fs::remove_file(&bashrc).unwrap();
        std::fs::write(&bashrc, b"unreadable").unwrap();
        std::fs::set_permissions(&bashrc, fs::Permissions::from_mode(0o0)).unwrap();
        rejected();

        std::fs::remove_file(&bashrc).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            account_home.join(".profile"),
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .unwrap();
        rejected();
    }

    #[test]
    fn a_source_written_by_hand_after_a_failed_init_is_preserved() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        let bashrc = account_home.join(".bashrc");
        std::os::unix::fs::symlink("elsewhere", &bashrc).unwrap();
        assert!(init(&account_home, &xdg_data_home, &local_home).is_err());

        let source = ensure_owned_directory(&xdg_data_home.join("eden-home/source")).unwrap();
        std::fs::write(source.join("dot_bashrc"), b"by hand").unwrap();
        std::fs::remove_file(&bashrc).unwrap();
        std::fs::write(&bashrc, b"account").unwrap();
        init(&account_home, &xdg_data_home, &local_home).unwrap();

        assert_eq!(
            std::fs::read(source.join("dot_bashrc")).unwrap(),
            b"by hand"
        );
    }

    #[test]
    fn seeding_preserves_privacy_and_emptiness() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        for (name, contents, mode) in [
            (".bashrc", "public", 0o644),
            (".profile", "secret", 0o600),
            (".zshrc", "", 0o644),
            (".zlogin", "", 0o600),
        ] {
            let path = account_home.join(name);
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }

        init(&account_home, &xdg_data_home, &local_home).unwrap();

        let mut names: Vec<_> = std::fs::read_dir(xdg_data_home.join("eden-home/source"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "dot_bashrc",
                "empty_dot_zshrc",
                "private_dot_profile",
                "private_empty_dot_zlogin"
            ]
        );
    }

    #[test]
    fn rejects_equal_local_home() {
        let context = TestContext::new();
        let xdg_data_home = context.root().join("xdg-data-init");

        assert!(init(context.home(), &xdg_data_home, context.home()).is_err());
    }

    #[test]
    fn source_edits_are_applied_on_each_run_and_force_is_forwarded() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        std::fs::write(account_home.join(".bashrc"), b"first").unwrap();
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let log = context.root().join("chezmoi-args");
        let script = format!(
            r#"
if [ "${{1:-}}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
case "$*" in
  *" status") exit 0 ;;
esac
printf '%s\n' "$*" >> '{}'
source_path=
destination_path=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --source) source_path=$2; shift 2 ;;
    --destination) destination_path=$2; shift 2 ;;
    *) shift ;;
  esac
done
cp "$source_path/dot_bashrc" "$destination_path/.bashrc"
"#,
            log.display()
        );
        let chezmoi = Chezmoi::new(context.fake_command("chezmoi", &script));

        let result_file = context.root().join("apply-result.json");
        apply_with_chezmoi(
            &state,
            &local_home,
            &chezmoi,
            Some(&result_file),
            true,
            false,
        )
        .unwrap();
        let recorded: ApplyResultRecord =
            serde_json::from_slice(&std::fs::read(&result_file).unwrap()).unwrap();
        assert_eq!(recorded.outcome, "applied");
        assert_eq!(recorded.exit_code, 0);
        assert_eq!(std::fs::read(local_home.join(".bashrc")).unwrap(), b"first");
        std::fs::write(state.source.join("dot_bashrc"), b"second").unwrap();
        apply_with_chezmoi(&state, &local_home, &chezmoi, None, true, false).unwrap();
        assert_eq!(
            std::fs::read(local_home.join(".bashrc")).unwrap(),
            b"second"
        );
        assert!(
            std::fs::read_to_string(log)
                .unwrap()
                .contains("--force=true")
        );
    }

    #[test]
    fn a_cleared_cache_is_created_again_but_a_foreign_one_is_refused() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&LocalPaths::new(&local_home).state_file()).unwrap();
        let chezmoi = Chezmoi::new(context.fake_command(
            "chezmoi",
            "[ \"$1\" != --version ] || echo 'chezmoi version v2.75.0'",
        ));
        let apply = || apply_with_chezmoi(&state, &local_home, &chezmoi, None, false, false);
        fs::remove_dir_all(local_home.join(".cache")).unwrap();

        status_for_state(&state, &local_home, &chezmoi).unwrap();
        assert!(!state.cache.exists());
        apply().unwrap();
        assert!(state.cache.is_dir());

        fs::remove_dir(&state.cache).unwrap();
        std::os::unix::fs::symlink(context.root(), &state.cache).unwrap();
        assert!(apply().is_err());
    }

    #[test]
    fn init_replaces_only_abandoned_stages() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        std::fs::write(account_home.join(".bashrc"), b"seeded").unwrap();
        let root = ensure_owned_directory(&xdg_data_home.join("eden-home")).unwrap();
        let abandoned = ensure_owned_directory(&root.join(".source-stage-1-1")).unwrap();
        std::fs::write(abandoned.join("dot_bashrc"), b"partial").unwrap();
        std::fs::File::open(&abandoned)
            .unwrap()
            .set_modified(SystemTime::now() - 2 * ABANDONED_STAGE_AGE)
            .unwrap();
        let recent = ensure_owned_directory(&root.join(".source-stage-2-2")).unwrap();

        init(&account_home, &xdg_data_home, &local_home).unwrap();

        assert_eq!(
            std::fs::read(root.join("source/dot_bashrc")).unwrap(),
            b"seeded"
        );
        assert!(!abandoned.exists());
        assert!(recent.exists());
    }

    #[test]
    fn concurrent_inits_on_two_hosts_share_one_complete_source() {
        let context = TestContext::new();
        let account_home = context.home();
        let xdg_data_home = context.root().join("xdg-data-init");
        for name in SHELL_FILES {
            std::fs::write(account_home.join(name), name).unwrap();
        }
        std::thread::scope(|scope| {
            for host in ["a", "b", "c", "d"] {
                let local_home = context.root().join(host);
                std::fs::create_dir(&local_home).unwrap();
                let xdg_data_home = &xdg_data_home;
                scope.spawn(move || init(account_home, xdg_data_home, &local_home).unwrap());
            }
        });

        let root = xdg_data_home.join("eden-home");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_dir(root.join("source")).unwrap().count(),
            SHELL_FILES.len()
        );
    }

    #[test]
    fn status_reports_initialized_paths_even_without_chezmoi() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();

        let missing = Chezmoi::new(context.root().join("missing-chezmoi"));
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let status = status_for_state(&state, &local_home, &missing).unwrap();

        assert!(status.contains("state: initialized"));
        assert!(status.contains("chezmoi: unavailable"));
        assert!(status.contains("persistent state:"));
        assert!(status.contains("cache:"));
    }

    #[test]
    fn concurrent_applies_wait_for_each_other() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&LocalPaths::new(&local_home).state_file()).unwrap();
        let busy = context.root().join("busy");
        let program = context.fake_command(
            "chezmoi",
            &format!(
                "case \"$*\" in --version) printf 'chezmoi version v2.75.0\\n' ;; *\" status\") ;; *) mkdir '{0}'; sleep 0.02; rmdir '{0}' ;; esac",
                busy.display()
            ),
        );
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let chezmoi = Chezmoi::new(program.clone());
                    apply_with_chezmoi(&state, &local_home, &chezmoi, None, false, false).unwrap();
                });
            }
        });
    }

    #[test]
    fn records_conflict_and_external_failure_in_result_file() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let state = load_state(&local_home.join(".local/state/eden-home/init.json")).unwrap();
        let conflict_chezmoi = context.fake_command(
            "chezmoi-conflict",
            r#"
if [ "${1:-}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
case "$*" in
  *" managed --include=dirs") exit 0 ;;
  *" status") printf 'MM .bashrc\n'; exit 0 ;;
  *" state dump --format=json") printf '{"entryState":{}}'; exit 0 ;;
  *) exit 1 ;;
esac
"#,
        );
        let conflict_result = context.root().join("conflict-result.json");
        let err = apply_with_chezmoi(
            &state,
            &local_home,
            &Chezmoi::new(conflict_chezmoi),
            Some(&conflict_result),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        let parsed: ApplyResultRecord =
            serde_json::from_slice(&std::fs::read(&conflict_result).unwrap()).unwrap();
        assert_eq!(parsed.outcome, "conflict");
        assert_eq!(parsed.exit_code, 1);

        let crash_chezmoi = context.fake_command(
            "chezmoi-crash",
            r#"
if [ "${1:-}" = "--version" ]; then
  printf 'chezmoi version v2.75.0\n'
  exit 0
fi
case "$*" in
  *" managed --include=dirs" | *" status") exit 0 ;;
esac
exit 1
"#,
        );
        let crash_result = context.root().join("crash-result.json");
        let err = apply_with_chezmoi(
            &state,
            &local_home,
            &Chezmoi::new(crash_chezmoi),
            Some(&crash_result),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        let parsed: ApplyResultRecord =
            serde_json::from_slice(&std::fs::read(&crash_result).unwrap()).unwrap();
        assert_eq!(parsed.outcome, "external-failure");
        assert_eq!(parsed.exit_code, 1);
    }

    #[test]
    fn records_safety_failures_of_the_apply_step_in_the_result_file() {
        let context = TestContext::new();
        let (account_home, xdg_data_home, local_home) = paths(&context);
        init(&account_home, &xdg_data_home, &local_home).unwrap();
        let local_paths = LocalPaths::new(&local_home);
        let state = load_state(&local_paths.state_file()).unwrap();
        let apply_lock = local_paths.apply_lock();
        let result_file = context.root().join("result.json");
        let expect_safety_failure = |state: &InitState, chezmoi: &Chezmoi| {
            let error = apply_with_chezmoi(
                state,
                &local_home,
                chezmoi,
                Some(&result_file),
                false,
                false,
            )
            .unwrap_err();
            let record: ApplyResultRecord =
                serde_json::from_slice(&fs::read(&result_file).unwrap()).unwrap();
            assert_eq!(record.outcome, "safety-failure");
            assert_eq!(record.exit_code, error.exit_code());
            fs::remove_file(&result_file).unwrap();
        };
        let unused = Chezmoi::new(context.root().join("missing-chezmoi"));

        // The state does not describe this local home.
        let mut moved = state.clone();
        moved.local_home = context.root().join("other");
        expect_safety_failure(&moved, &unused);

        // The lock cannot be taken.
        fs::create_dir(&apply_lock).unwrap();
        expect_safety_failure(&state, &unused);
        fs::remove_dir(&apply_lock).unwrap();

        // The apply succeeds, but the lock was lost meanwhile.
        let lock_remover = context.fake_command(
            "chezmoi",
            &format!(
                "case \"$*\" in --version) printf 'chezmoi version v2.75.0\\n' ;; *\" status\") ;; *) rm -f '{}' ;; esac",
                apply_lock.display()
            ),
        );
        expect_safety_failure(&state, &Chezmoi::new(lock_remover));
    }
}
