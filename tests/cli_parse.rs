use std::process::{Command, Output};

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_uhr-preprocessor"))
        .args(args)
        .env_remove("RUST_LOG")
        .env("OTEL_SDK_DISABLED", "true")
        .output()
        .unwrap()
}

#[test]
fn help_and_version_exit_successfully_without_loading_config() {
    let help = cli(&["--help"]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for command in [
        "check-config",
        "discover",
        "prepare-labels",
        "scan",
        "plan",
        "extract",
        "validate-base",
        "validate",
        "stats",
        "run",
    ] {
        assert!(help.contains(command));
    }
    assert!(help.contains("--config <FILE>"));
    let stage_help = cli(&["extract", "--config=does-not-exist.toml", "--help"]);
    assert!(stage_help.status.success());
    assert!(
        String::from_utf8(stage_help.stdout)
            .unwrap()
            .contains("--config <FILE>")
    );
    let version = cli(&["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        concat!("uhr-preprocessor ", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn global_config_is_accepted_before_and_after_the_subcommand() {
    for args in [
        vec!["check-config", "--config", "does-not-exist.toml"],
        vec!["--config", "does-not-exist.toml", "check-config"],
        vec!["check-config", "--config=does-not-exist.toml"],
        vec!["--config=does-not-exist.toml", "check-config"],
    ] {
        let output = cli(&args);
        // All forms reach the common config loader, which rejects the missing file.
        assert_eq!(output.status.code(), Some(1), "args={args:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("CONFIG_FAILED"), "args={args:?}: {error}");
        assert!(
            error.contains("does-not-exist.toml"),
            "args={args:?}: {error}"
        );
    }
}

#[test]
fn invalid_cli_arguments_fail_before_loading_config() {
    for args in [
        vec![],
        vec!["unknown-stage"],
        vec!["scan"],
        vec!["scan", "--config"],
        vec!["scan", "--config=a.toml", "--unknown"],
        vec!["scan", "--config=a.toml", "--config=b.toml"],
        vec!["scan", "--config=a.toml", "extra"],
    ] {
        let output = cli(&args);
        assert_eq!(output.status.code(), Some(2), "args={args:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains("Usage:") || error.contains("--help"),
            "args={args:?}: {error}"
        );
        assert!(!error.contains("config I/O:"), "args={args:?}: {error}");
    }
}
