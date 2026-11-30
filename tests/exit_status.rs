//! How the command line ends: a second copy exits with a status of its own,
//! which the systemd units do not restart, and printing into a closed pipe is
//! not a panic. None of these options starts anything graphical (`--check`
//! takes the state directory's lock first), so they run without a display.
#![cfg(unix)]
use std::{
    fs::OpenOptions,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    process::{Command, Stdio},
};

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

/// A standard output nobody reads, as when the next command of a pipeline has
/// already exited: a pipe whose read end is closed, so the first write fails.
fn stdout_without_reader() -> Stdio {
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe { libc::close(fds[0]) };
    Stdio::from(unsafe { OwnedFd::from_raw_fd(fds[1]) })
}

#[test]
fn printing_into_a_closed_pipe_ends_quietly() {
    let dir = directory().with_extension("pipe");
    for args in [
        vec!["--help".to_owned()],
        vec!["--version".to_owned()],
        vec!["--print-default-config".to_owned()],
        vec![
            "--check".to_owned(),
            "--state-dir".to_owned(),
            dir.display().to_string(),
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_insomemo"))
            .args(&args)
            .stdout(stdout_without_reader())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
        assert!(stderr.is_empty(), "{args:?} wrote to stderr: {stderr}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A write that fails for another reason must not be swallowed: a full disk
/// behind `> config.json` would otherwise look like success.
#[cfg(target_os = "linux")]
#[test]
fn other_write_errors_still_fail() {
    let output = Command::new(env!("CARGO_BIN_EXE_insomemo"))
        .arg("--print-default-config")
        .stdout(std::fs::File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Cannot write to standard output"),
        "{stderr}"
    );
}
