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
fn commands_that_need_an_installation_say_that_it_is_missing() {
    let context = TestContext::new();
    for arguments in [
        &["prune", "--yes"][..],
        &["run", "true"],
        &["hook", "bash"],
        &["uninstall", "--yes"],
        &["unexpose", "/tmp/tool"],
    ] {
        let output = run(&context, arguments, None);

        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("PixiEden is not installed"));
    }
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

/// Run `install` with a proxy that refuses every connection, so that a missing refusal can
/// never reach the network.
fn install_offline(context: &TestContext, arguments: &[&str]) -> Output {
    context
        .isolated_command(env!("CARGO_BIN_EXE_pixi-eden"))
        .env("https_proxy", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("PIXI_EDEN_MACHINE_ID", "test-machine")
        .arg("install")
        .args(arguments)
        .output()
        .expect("run pixi-eden install")
}

#[test]
fn local_mode_is_refused_in_an_account_home_that_uses_nfs_mode() {
    let context = TestContext::new();
    context.write_fixture("home/.local/state/pixi-eden-nfs/current.json", "{}");

    for arguments in [&["--yes"][..], &["--yes", "--home-mode", "local"]] {
        let output = install_offline(&context, arguments);

        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(message.contains("already uses NFS mode"), "{message}");
        assert!(!context.root().join("xdg-state/pixi-eden").exists());
    }
}

#[test]
fn nfs_mode_is_refused_in_an_account_home_that_uses_local_mode() {
    let context = TestContext::new();
    context.write_fixture("xdg-state/pixi-eden/state.json", "{}");
    let local_home = context.root().join("local");
    std::fs::create_dir(&local_home).expect("create local home");
    let local_home_argument = local_home.to_str().expect("UTF-8 path");

    let output = install_offline(
        &context,
        &[
            "--yes",
            "--home-mode",
            "nfs",
            "--local-home",
            local_home_argument,
        ],
    );

    assert_eq!(output.status.code(), Some(1));
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("installed in local mode"), "{message}");
    assert!(!context.home().join(".local/state/pixi-eden-nfs").exists());
    assert_eq!(std::fs::read_dir(&local_home).expect("list").count(), 0);
}
