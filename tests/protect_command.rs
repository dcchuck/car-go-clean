#![cfg(unix)]

use car_go_clean::activity::{NoopProcessInspector, ProcessInspector};
use car_go_clean::protect_command::{
    protect_command_claim, protect_command_verdicts, ProtectCommandInspector, ProtectVerdict,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn projects(count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|index| PathBuf::from(format!("/work/{index}")))
        .collect()
}

fn script(dir: &Path, body: &str) -> String {
    let path = dir.join("protect");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn exit_zero_claims_and_exit_one_releases() {
    let dir = tempfile::tempdir().unwrap();
    let program = script(
        dir.path(),
        r#"case "$1" in */keep) exit 0 ;; *) exit 1 ;; esac"#,
    );

    assert!(protect_command_claim(&program, &[], Path::new("/work/keep")).is_some());
    assert!(protect_command_claim(&program, &[], Path::new("/work/free")).is_none());
}

#[test]
fn configured_arguments_come_before_the_project_path() {
    let dir = tempfile::tempdir().unwrap();
    let program = script(
        dir.path(),
        r#"[ "$1" = check ] && [ "$2" = /work/keep ] && exit 0; exit 1"#,
    );

    assert!(protect_command_claim(&program, &["check".into()], Path::new("/work/keep")).is_some());
}

#[test]
fn failures_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let project = Path::new("/work/any");

    let other_exit = script(dir.path(), "exit 3");
    assert_eq!(
        protect_command_claim(&other_exit, &[], project).as_deref(),
        Some("protect_command exited 3")
    );

    let signaled = script(dir.path(), "kill -9 $$");
    assert!(protect_command_claim(&signaled, &[], project).is_some());

    let missing = dir.path().join("missing").to_string_lossy().into_owned();
    assert!(protect_command_claim(&missing, &[], project)
        .unwrap()
        .starts_with("protect_command failed to start"));
}

#[test]
fn inspector_adds_claims_to_inner_activity() {
    let dir = tempfile::tempdir().unwrap();
    let command = vec![script(
        dir.path(),
        r#"case "$1" in */keep) exit 0 ;; *) exit 1 ;; esac"#,
    )];
    let projects = vec![PathBuf::from("/work/keep"), PathBuf::from("/work/free")];

    let signals = ProtectCommandInspector::new(&NoopProcessInspector, &command)
        .active_projects(&projects)
        .unwrap();

    assert_eq!(signals.len(), 1);
    assert_eq!(signals[0].project_path, PathBuf::from("/work/keep"));
    assert_eq!(signals[0].reason, "protect_command claimed project");
}

#[test]
fn empty_command_claims_nothing() {
    let projects = vec![PathBuf::from("/work/keep")];

    let signals = ProtectCommandInspector::new(&NoopProcessInspector, &[])
        .active_projects(&projects)
        .unwrap();

    assert!(signals.is_empty());
}

#[test]
fn a_hung_command_delays_a_sample_by_one_shared_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let program = script(dir.path(), "exec sleep 30");

    let started = Instant::now();
    let verdicts =
        protect_command_verdicts(&program, &[], &projects(20), Duration::from_millis(300));

    // 20 projects with a per-run timeout would take 20 x 300ms.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(verdicts.len(), 20);
    assert!(verdicts
        .iter()
        .all(|verdict| *verdict == ProtectVerdict::Failed("protect_command timed out".into())));
}

#[test]
fn runs_overlap_instead_of_queueing() {
    let dir = tempfile::tempdir().unwrap();
    let program = script(dir.path(), "sleep 0.3; exit 1");

    let started = Instant::now();
    let verdicts = protect_command_verdicts(&program, &[], &projects(16), Duration::from_secs(10));

    // One at a time this is 16 x 300ms; eight at a time, about 600ms.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(verdicts
        .iter()
        .all(|verdict| *verdict == ProtectVerdict::Released));
}

#[test]
fn a_timeout_kills_what_the_command_started() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let program = script(
        dir.path(),
        &format!("sleep 30 &\necho $! > '{}'\nwait", pid_file.display()),
    );

    let verdicts = protect_command_verdicts(
        &program,
        &[],
        &[PathBuf::from("/work/any")],
        Duration::from_millis(300),
    );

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

#[test]
fn inspector_reports_each_failed_project_once() {
    let dir = tempfile::tempdir().unwrap();
    let command = vec![script(
        dir.path(),
        r#"case "$1" in */bad) exit 3 ;; */keep) exit 0 ;; *) exit 1 ;; esac"#,
    )];
    let projects = vec![
        PathBuf::from("/work/bad"),
        PathBuf::from("/work/keep"),
        PathBuf::from("/work/free"),
    ];
    let inspector = ProtectCommandInspector::new(&NoopProcessInspector, &command);

    let signals = inspector.active_projects(&projects).unwrap();
    inspector.active_projects(&projects).unwrap();
    assert!(inspector.fresh_claim(Path::new("/work/bad")).is_some());

    assert_eq!(signals.len(), 2, "the failed project is claimed too");
    assert_eq!(
        inspector.take_failures(),
        vec![(
            PathBuf::from("/work/bad"),
            "protect_command exited 3".to_string()
        )]
    );
    assert!(inspector.take_failures().is_empty());
}
