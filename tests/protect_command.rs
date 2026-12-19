#![cfg(unix)]

use car_go_clean::protect_command::{
    protect_command_verdicts, ProtectVerdict, PROTECT_COMMAND_TIMEOUT,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn script(dir: &Path, body: &str) -> Vec<String> {
    // Execute an existing binary. Executing a just-written script can
    // race other tests forking with its writer open (ETXTBSY on Linux).
    vec![
        "/bin/sh".into(),
        "-c".into(),
        body.into(),
        dir.join("protect").to_string_lossy().into_owned(),
    ]
}

fn verdict(command: &[String], project: &str) -> ProtectVerdict {
    protect_command_verdicts(command, &[PathBuf::from(project)], PROTECT_COMMAND_TIMEOUT)
        .pop()
        .unwrap()
}

fn projects(count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|index| PathBuf::from(format!("/work/{index}")))
        .collect()
}

#[test]
fn exit_zero_claims_and_exit_ten_releases() {
    let dir = tempfile::tempdir().unwrap();
    let command = script(
        dir.path(),
        r#"case "$1" in */keep) exit 0 ;; *) exit 10 ;; esac"#,
    );

    assert_eq!(verdict(&command, "/work/keep"), ProtectVerdict::Claimed);
    assert_eq!(verdict(&command, "/work/free"), ProtectVerdict::Released);
}

#[test]
fn configured_arguments_come_before_the_project_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = script(
        dir.path(),
        r#"[ "$1" = check ] && [ "$2" = /work/keep ] && exit 0; exit 10"#,
    );
    command.push("check".into());

    assert_eq!(verdict(&command, "/work/keep"), ProtectVerdict::Claimed);
}

#[test]
fn failures_fail_closed() {
    let dir = tempfile::tempdir().unwrap();

    assert_eq!(
        verdict(&script(dir.path(), "set -e\nfalse"), "/work/any"),
        ProtectVerdict::Failed("protect_command exited 1".into())
    );
    assert_eq!(
        verdict(&script(dir.path(), "exit 3"), "/work/any"),
        ProtectVerdict::Failed("protect_command exited 3".into())
    );
    assert_eq!(
        verdict(&script(dir.path(), "kill -9 $$"), "/work/any"),
        ProtectVerdict::Failed("protect_command terminated by a signal".into())
    );
    let missing = vec![dir.path().join("missing").to_string_lossy().into_owned()];
    assert!(matches!(
        verdict(&missing, "/work/any"),
        ProtectVerdict::Failed(reason) if reason.starts_with("protect_command failed to start")
    ));
}

#[test]
fn empty_command_releases_everything() {
    assert_eq!(
        protect_command_verdicts(&[], &projects(2), PROTECT_COMMAND_TIMEOUT),
        vec![ProtectVerdict::Released; 2]
    );
}

#[test]
fn each_run_has_its_own_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let command = script(
        dir.path(),
        r#"case "$1" in /work/[0-7]) exec sleep 30 ;; *) exit 10 ;; esac"#,
    );

    // Fill every slot. The second wave must still get its own deadline.
    let verdicts = protect_command_verdicts(&command, &projects(20), Duration::from_secs(2));

    assert!(verdicts[..8].iter().all(|verdict|
        matches!(verdict, ProtectVerdict::Failed(reason) if reason == "protect_command timed out")
    ), "{verdicts:?}");
    assert!(verdicts[8..]
        .iter()
        .all(|verdict| *verdict == ProtectVerdict::Released));
}

#[test]
fn runs_overlap_instead_of_queueing() {
    let dir = tempfile::tempdir().unwrap();
    // The first command can finish only if a second one starts.
    let command = script(
        dir.path(),
        r#"ready="$(dirname "$0")/ready"
if [ "$1" = /work/0 ]; then
    while [ ! -f "$ready" ]; do sleep 0.05; done
else
    touch "$ready"
fi
exit 10"#,
    );
    let verdicts = protect_command_verdicts(&command, &projects(2), PROTECT_COMMAND_TIMEOUT);
    assert!(verdicts
        .iter()
        .all(|verdict| *verdict == ProtectVerdict::Released));
}

#[test]
fn a_timeout_kills_what_the_command_started() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let command = script(
        dir.path(),
        &format!("sleep 30 &\necho $! > '{}'\nwait", pid_file.display()),
    );

    let verdicts = protect_command_verdicts(&command, &projects(1), Duration::from_secs(2));

    assert_eq!(
        verdicts,
        vec![ProtectVerdict::Failed("protect_command timed out".into())]
    );
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "grandchild {pid} still running"
    );
}
