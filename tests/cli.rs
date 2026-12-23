//! Runs the real program, the way a user would.

use std::process::{Command, Output};

fn hookjar(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hookjar"))
        .args(args)
        .output()
        .expect("hookjar should start")
}

#[test]
fn version_prints_name_and_version() {
    let out = hookjar(&["--version"]);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        concat!("hookjar ", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn help_explains_what_it_does() {
    let out = hookjar(&["--help"]);

    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Receives webhooks for your app"));
}

#[test]
fn wrong_usage_exits_with_2() {
    for args in [
        &[][..],
        &["--no-such-option"],
        &["no-such-command"],
        &["listen"],
        &["listen", "--forward", "localhost:8080"],
        &["listen", "--forward", "http://localhost", "--max-body", "0"],
        &["listen", "--forward", "http://localhost", "--timeout", "30"],
        &[
            "listen",
            "--forward",
            "http://localhost",
            "--concurrency",
            "0",
        ],
        &[
            "listen",
            "--forward",
            "http://localhost",
            "--max-attempts",
            "0",
        ],
        &["listen", "--forward", "http://localhost", "--priority", "a"],
    ] {
        let out = hookjar(args);

        assert_eq!(out.status.code(), Some(2), "arguments: {args:?}");
        assert!(!out.stderr.is_empty(), "arguments: {args:?}");
    }
}
