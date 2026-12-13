use std::io::Read;
use std::process::{Command, Stdio};

const EXE: &str = env!("CARGO_BIN_EXE_hrn-desk");

#[test]
fn version_prints_through_a_pipe() {
    let out = Command::new(EXE).arg("--version").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.trim(), concat!("hrn-desk ", env!("CARGO_PKG_VERSION")));
}

/// The reader goes away before the line is written: exit 0, not a panic (101).
#[test]
fn version_survives_a_closed_pipe() {
    for _ in 0..5 {
        let mut child = Command::new(EXE)
            .arg("--version")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let mut err = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "{status:?} {err}");
        assert!(!err.contains("panicked"), "{err}");
    }
}

#[test]
fn help_exits_zero_and_bad_flags_two() {
    let help = Command::new(EXE).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--mock"));
    let bad = Command::new(EXE).arg("--bogus").output().unwrap();
    assert_eq!(bad.status.code(), Some(2));
}
