use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_home-out"))
        .args(args)
        .output()
        .expect("run home-out")
}

#[test]
fn prints_parser_generated_help_to_stdout() {
    let output = run(&["help"]);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: home-out"));
}

#[test]
fn reports_invalid_options_with_usage_status() {
    let output = run(&["status", "--unknown"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
}

#[test]
fn reports_unimplemented_commands_as_failures() {
    let output = run(&["status"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not implemented"));
}
