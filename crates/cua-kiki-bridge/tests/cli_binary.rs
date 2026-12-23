//! CLI surface checks for the Form A binary: the manual argument parser
//! writes `--version` to stdout and usage errors to stderr with exit code 2,
//! never mixing diagnostics into protocol stdout.

use std::process::Command;

#[test]
fn version_prints_to_stdout_and_bad_flags_fail_with_usage_on_stderr() {
    let exe = env!("CARGO_BIN_EXE_cua-kiki-bridge");
    let version = Command::new(exe)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(version.status.success(), "status: {:?}", version.status);
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        format!("cua-kiki-bridge {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(
        version.stderr.is_empty(),
        "stderr: {:?}",
        String::from_utf8_lossy(&version.stderr)
    );

    let bad = Command::new(exe)
        .arg("--mode")
        .arg("cli")
        .output()
        .expect("run bad mode");
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        bad.stdout.is_empty(),
        "usage errors must not pollute stdout: {:?}",
        bad.stdout
    );
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("invalid value for --mode"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("Usage:"),
        "stderr must include usage: {stderr}"
    );

    let missing = Command::new(exe)
        .arg("--ipc-endpoint")
        .output()
        .expect("run missing endpoint");
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
}
