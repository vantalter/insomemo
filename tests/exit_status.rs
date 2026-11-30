//! A second copy exits with a status of its own, which the systemd units do
//! not restart. `--check` opens the state directory, and so takes its lock,
//! before anything graphical starts, so this runs without a display.
#![cfg(unix)]
use std::{fs::OpenOptions, os::fd::AsRawFd, path::PathBuf, process::Command};

/// Sysexits' EX_TEMPFAIL; the same value is in the packaged service units.
const ALREADY_RUNNING: i32 = 75;

fn check(dir: &std::path::Path) -> Option<i32> {
    Command::new(env!("CARGO_BIN_EXE_insomemo"))
        .arg("--check")
        .arg("--state-dir")
        .arg(dir)
        .output()
        .unwrap()
        .status
        .code()
}

fn directory() -> PathBuf {
    std::env::temp_dir().join(format!("insomemo-exit-{}", std::process::id()))
}

#[test]
fn another_instance_gives_its_own_exit_status() {
    let dir = directory();
    std::fs::create_dir_all(&dir).unwrap();
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("daemon.lock"))
        .unwrap();
    // Held as a running instance would hold it.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    assert_eq!(check(&dir), Some(ALREADY_RUNNING));
    drop(lock);
    assert_eq!(check(&dir), Some(0), "free again once the lock is released");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn other_failures_keep_exit_status_one() {
    let dir = directory().with_extension("failure");
    std::fs::create_dir_all(&dir).unwrap();
    // An unreadable state file is a failure, not a second copy.
    std::fs::write(dir.join("state.json"), "not json").unwrap();
    assert_eq!(check(&dir), Some(1));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_service_units_do_not_restart_that_status() {
    for unit in [
        include_str!("../packaging/insomemo.service"),
        include_str!("../packaging/linux/insomemo.service"),
    ] {
        assert!(
            unit.lines()
                .any(|line| line == format!("RestartPreventExitStatus={ALREADY_RUNNING}")),
            "a unit does not list status {ALREADY_RUNNING}"
        );
    }
}
