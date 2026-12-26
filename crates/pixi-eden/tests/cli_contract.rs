use eden_test_support::TestContext;
use std::process::Output;

fn run(context: &TestContext, args: &[&str], current_dir: Option<&std::path::Path>) -> Output {
    let mut command = context.isolated_command(env!("CARGO_BIN_EXE_pixi-eden"));
    command.args(args);
    if let Some(path) = current_dir {
        command.current_dir(path);
    }
    command.output().expect("run pixi-eden")
}

#[test]
fn prints_parser_generated_help_to_stdout() {
    let context = TestContext::new();
    let output = run(&context, &["help"], None);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: pixi-eden"));
}

#[test]
fn reports_invalid_options_with_usage_status() {
    let context = TestContext::new();
    let output = run(&context, &["status", "--unknown"], None);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
}

#[test]
fn reports_non_nfs_prune_as_usage_failure() {
    let context = TestContext::new();
    let output = run(&context, &["prune"], None);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("available only in NFS mode")
            || String::from_utf8_lossy(&output.stderr).contains("pixi-eden-nfs")
            || String::from_utf8_lossy(&output.stderr).contains("state file is unavailable")
    );
}

#[test]
fn status_reports_uninstalled_state_without_failing() {
    let context = TestContext::new();
    let output = run(&context, &["status"], None);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("state: not installed"));
}

#[test]
fn version_reports_uninstalled_local_payload() {
    let context = TestContext::new();
    let output = run(&context, &["version"], None);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("local payload: not installed"));
}

#[test]
fn rejects_direnv_force_without_creating_project_files() {
    let context = TestContext::new();
    let output = run(
        &context,
        &["generate", "direnv", "--force"],
        Some(context.root()),
    );

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!context.root().join(".envrc").exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--force"));
}

#[test]
fn invalid_state_is_reported_without_partial_hook_output() {
    let context = TestContext::new();
    let output = run(&context, &["hook", "bash"], None);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[test]
fn run_requires_a_command_with_usage_status() {
    let context = TestContext::new();
    let output = run(&context, &["run"], None);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
}

#[test]
fn shell_rejects_non_interactive_input() {
    let context = TestContext::new();
    let output = run(&context, &["shell"], None);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("interactive TTY"));
}
