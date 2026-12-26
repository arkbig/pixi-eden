use eden_test_support::TestContext;
use std::fs;
use std::process::Output;

fn run(context: &TestContext, args: &[&str]) -> Output {
    let mut command = context.isolated_command(env!("CARGO_BIN_EXE_home-out"));
    command.args(args).output().expect("run home-out")
}

#[test]
fn prints_parser_generated_help_to_stdout() {
    let context = TestContext::new();
    let output = run(&context, &["help"]);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: home-out"));
}

#[test]
fn reports_invalid_options_with_usage_status() {
    let context = TestContext::new();
    let output = run(&context, &["status", "--unknown"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
}

#[test]
fn reports_uninitialized_status_as_a_readable_result() {
    let context = TestContext::new();
    let output = run(&context, &["status"]);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("state: uninitialized"));
}

#[test]
fn runs_as_a_standalone_binary_from_an_empty_directory() {
    let context = TestContext::new();
    let standalone_dir = context.root().join("standalone");
    let standalone_binary = standalone_dir.join("home-out");
    fs::create_dir(&standalone_dir).expect("create standalone directory");
    fs::copy(env!("CARGO_BIN_EXE_home-out"), &standalone_binary).expect("copy standalone binary");

    let help = context
        .isolated_command(&standalone_binary)
        .arg("help")
        .output()
        .expect("run standalone home-out help");
    assert!(help.status.success());

    let invalid = context
        .isolated_command(&standalone_binary)
        .args(["status", "--unknown"])
        .output()
        .expect("run standalone home-out invalid option");
    assert_eq!(invalid.status.code(), Some(2));
}

#[test]
fn non_interactive_init_requires_a_preexisting_local_home() {
    let context = TestContext::new();
    let local_home = context.root().join("missing-local-home");

    let output = context
        .isolated_command(env!("CARGO_BIN_EXE_home-out"))
        .args(["init", "--local-home"])
        .arg(&local_home)
        .output()
        .expect("run non-interactive home-out init");

    assert_eq!(output.status.code(), Some(1));
    assert!(!local_home.exists());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("must exist before non-interactive init")
    );
}
