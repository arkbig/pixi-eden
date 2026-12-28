use eden_test_support::TestContext;
use std::fs;
use std::process::Output;

fn run(context: &TestContext, args: &[&str]) -> Output {
    let mut command = context.isolated_command(env!("CARGO_BIN_EXE_eden-home"));
    command.args(args).output().expect("run eden-home")
}

#[test]
fn prints_parser_generated_help_to_stdout() {
    let context = TestContext::new();
    let output = run(&context, &["help"]);

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: eden-home"));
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
    let standalone_binary = standalone_dir.join("eden-home");
    fs::create_dir(&standalone_dir).expect("create standalone directory");
    fs::copy(env!("CARGO_BIN_EXE_eden-home"), &standalone_binary).expect("copy standalone binary");

    let help = context
        .isolated_command(&standalone_binary)
        .arg("help")
        .output()
        .expect("run standalone eden-home help");
    assert!(help.status.success());

    let invalid = context
        .isolated_command(&standalone_binary)
        .args(["status", "--unknown"])
        .output()
        .expect("run standalone eden-home invalid option");
    assert_eq!(invalid.status.code(), Some(2));
}

#[test]
fn non_interactive_init_requires_a_preexisting_local_home() {
    let context = TestContext::new();
    let local_home = context.root().join("missing-local-home");

    let output = context
        .isolated_command(env!("CARGO_BIN_EXE_eden-home"))
        .args(["init", "--local-home"])
        .arg(&local_home)
        .output()
        .expect("run non-interactive eden-home init");

    assert_eq!(output.status.code(), Some(1));
    assert!(!local_home.exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must be created beforehand"));
}

#[test]
fn records_an_unusable_local_home_as_a_safety_failure() {
    let context = TestContext::new();
    let local_home = context.root().join("local-home");
    let uninitialized = context.root().join("uninitialized");
    fs::create_dir(&local_home).expect("create local home");
    fs::create_dir(&uninitialized).expect("create uninitialized home");
    let init = context
        .isolated_command(env!("CARGO_BIN_EXE_eden-home"))
        .args(["init", "--local-home"])
        .arg(&local_home)
        .output()
        .expect("run eden-home init");
    assert!(init.status.success());
    // The initialized local home lost its source, so only its validation can fail.
    fs::remove_dir_all(context.root().join("xdg-data/eden-home/source")).expect("remove source");

    let result_file = context.root().join("result.json");
    let missing = context.root().join("missing");
    for (case, local_home) in [
        ("no HOME", None),
        ("no directory", Some(&missing)),
        ("no initialization", Some(&uninitialized)),
        ("no source", Some(&local_home)),
    ] {
        let mut command = context.isolated_command(env!("CARGO_BIN_EXE_eden-home"));
        command.args(["apply", "--result-file"]).arg(&result_file);
        match local_home {
            Some(path) => command.arg("--local-home").arg(path),
            None => command.env_remove("HOME"),
        };
        let output = command.output().expect("run eden-home apply");

        assert!(!output.status.success(), "{case}");
        let record = fs::read_to_string(&result_file).expect(case);
        assert!(record.contains("\"safety-failure\""), "{case}: {record}");
        let code = output.status.code().expect("exit code");
        assert!(
            record.contains(&format!("\"exit_code\": {code}")),
            "{case}: {record}"
        );
        fs::remove_file(&result_file).expect("remove result");
    }
}

#[test]
fn a_reader_that_closes_early_ends_the_output_quietly() {
    let context = TestContext::new();
    for command in ["status", "version", "help"] {
        let output = context
            .isolated_command("bash")
            .args(["-c", "exec 3> >(true); wait $!; exec \"$@\" >&3", "bash"])
            .args([env!("CARGO_BIN_EXE_eden-home"), command])
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{command}: {message}");
        assert!(message.is_empty(), "{command}: {message}");
    }
}

#[test]
fn an_apply_from_a_script_of_an_apply_fails_at_once() {
    let context = TestContext::new();
    let local_home = context.root().join("local");
    std::fs::create_dir(&local_home).unwrap();
    let eden_home = env!("CARGO_BIN_EXE_eden-home");
    context.fake_command(
        "chezmoi",
        &format!(
            r#"
case "$*" in
  --version) echo 'chezmoi version v2.75.0' ;;
  *" status") ;;
  *) [ -n "${{NESTED-}}" ] || NESTED=1 '{eden_home}' apply --local-home '{0}' ;;
esac
"#,
            local_home.display()
        ),
    );
    let run = |command: &str| {
        context
            .isolated_command(eden_home)
            .args([command, "--local-home"])
            .arg(&local_home)
            .output()
            .unwrap()
    };
    assert!(run("init").status.success());

    let started = std::time::Instant::now();
    let output = run("apply");

    let message = String::from_utf8_lossy(&output.stderr);
    assert!(started.elapsed().as_secs() < 30, "{message}");
    assert!(!output.status.success());
    assert!(
        message.contains("a script of an apply cannot apply again"),
        "{message}"
    );
}
