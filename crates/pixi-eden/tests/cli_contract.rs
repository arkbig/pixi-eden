use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let sequence = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "pixi-eden-contract-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create test directory");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove test directory");
    }
}

fn run(args: &[&str], current_dir: Option<&std::path::Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pixi-eden"));
    command.args(args);
    if let Some(path) = current_dir {
        command.current_dir(path);
    }
    command.output().expect("run pixi-eden")
}

#[test]
fn prints_parser_generated_help_to_stdout() {
    let output = run(&["help"], None);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: pixi-eden"));
}

#[test]
fn reports_invalid_options_with_usage_status() {
    let output = run(&["status", "--unknown"], None);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
}

#[test]
fn reports_unimplemented_commands_as_failures() {
    let output = run(&["status"], None);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not implemented"));
}

#[test]
fn rejects_direnv_force_without_creating_project_files() {
    let temp_dir = TempDir::new();
    let output = run(&["generate", "direnv", "--force"], Some(temp_dir.path()));

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!temp_dir.path().join(".envrc").exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--force"));
}
