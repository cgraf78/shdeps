//! Test binaries must not see the environment of whoever runs them.
//!
//! `tests/shell/clean-env.sh` starts them with a short list of variables, as
//! cargo's runner for this repository (`.cargo/config.toml`).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const RUNNER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/shell/clean-env.sh");
const PLANTED: &str = "planted-value-that-no-test-may-see";

#[test]
fn this_test_binary_was_started_by_the_runner() {
    // The mark is the process ID, which `exec` keeps.
    assert_eq!(
        std::env::var("TEST_ENV_CLEAN_PID").ok(),
        Some(std::process::id().to_string()),
        "run the tests with `cargo test` from inside the repository, so that \
         .cargo/config.toml starts them through tests/shell/clean-env.sh"
    );
    assert!(
        std::env::var_os("SHLVL").is_some(),
        "without SHLVL, Bash can load the ~/.bashrc of whoever runs the tests"
    );
}

/// Starts a program called `name` through the runner with made-up credentials
/// around it and returns what the program and its child see.
fn seen_by(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("shdeps-clean-env-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let program = dir.join(name);
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf 'arguments:%s\\n' \"$*\"\nenv\nsh -c env\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(RUNNER)
        .arg(&program)
        .args(["one", "two"])
        .env("GH_TOKEN", PLANTED)
        .env("FAKE_API_KEY", PLANTED)
        .env("SHDEPS_GITHUB_TOKEN_FILE", format!("/{PLANTED}"))
        .env("BASH_FUNC_planted%%", format!("() {{ : {PLANTED}\n}}"))
        .env("odd.token", PLANTED)
        .env("TEST_ENV_CLEAN_PID", "1")
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn a_test_binary_sees_no_credential_of_its_caller() {
    assert_clean(&seen_by("probe-0123456789abcdef"));
}

#[test]
fn a_doctest_sees_no_credential_of_its_caller() {
    assert_clean(&seen_by("rust_out"));
}

#[test]
fn a_path_that_env_would_misread_is_refused() {
    // Without the refusal `env` starts nothing and cargo reports a success.
    let status = Command::new(RUNNER)
        .arg("/a=b/probe-0123456789abcdef")
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

fn assert_clean(seen: &str) {
    assert!(seen.starts_with("arguments:one two\n"));
    assert!(seen.contains("\nPATH="));
    // Names only: outside this test the values could be real.
    let leaked: Vec<_> = seen
        .lines()
        .filter(|line| line.contains(PLANTED))
        .map(|line| line.split('=').next().unwrap_or_default())
        .collect();
    assert!(leaked.is_empty(), "visible in a test: {leaked:?}");
}

#[test]
fn cargo_run_keeps_the_settings_of_its_caller() {
    assert!(seen_by("shdeps").contains(&format!("GH_TOKEN={PLANTED}")));
}

/// Outside of Linux nothing can promise this. For root nothing changes, and
/// without a `setpriv` that works the tests start all the same.
#[cfg(target_os = "linux")]
#[test]
fn a_test_of_an_ordinary_user_cannot_gain_privileges() {
    use std::os::unix::fs::MetadataExt as _;

    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let works = Command::new("setpriv")
        .args(["--no-new-privs", "env"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let root = std::fs::metadata("/proc/self").unwrap().uid() == 0;
    if works && !root && status.contains("NoNewPrivs:") {
        assert!(status.contains("NoNewPrivs:\t1\n"), "sudo works in a test");
    }
}
