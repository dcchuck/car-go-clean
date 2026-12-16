//! `protect_command`: an external program that can veto cleanup of a project.
//! See docs/configuration.md, "External protection command".

use crate::safety::{CleanDecision, ProjectReview, SafetyOptions, SkipReason};
use crate::store::ErrorRecord;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// How long one run may take before it is killed and counts as a failure.
pub const PROTECT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// How many runs a batch keeps in flight at once.
const CONCURRENCY: usize = 8;

/// What the command said about one project: exit 0 claims it, exit 10 releases
/// it, and anything else is a failure, which callers treat as a claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtectVerdict {
    Released,
    Claimed,
    Failed(String),
}

/// `--include-active` and `--force` ignore claims, so the command is not run.
fn applies(safety: &SafetyOptions) -> bool {
    !safety.include_active && !safety.force
}

/// Asks the command, as one batch, about the reviews that are still
/// cleanable, and skips those it claims or fails to answer for as
/// `active_process`. Returns each failure with its project path.
pub fn skip_claimed<'r>(
    reviews: impl IntoIterator<Item = &'r mut ProjectReview>,
    command: &[String],
    safety: &SafetyOptions,
) -> Vec<(PathBuf, String)> {
    if command.is_empty() || !applies(safety) {
        return Vec::new();
    }
    let candidates: Vec<&mut ProjectReview> = reviews
        .into_iter()
        .filter(|review| review.decision == CleanDecision::Cleanable)
        .collect();
    let paths: Vec<PathBuf> = candidates
        .iter()
        .map(|review| review.path.clone())
        .collect();
    let verdicts = protect_command_verdicts(command, &paths, PROTECT_COMMAND_TIMEOUT);
    let mut failures = Vec::new();
    for (review, verdict) in candidates.into_iter().zip(verdicts) {
        if verdict == ProtectVerdict::Released {
            continue;
        }
        review.decision = CleanDecision::Skipped(SkipReason::ActiveProcess);
        if let ProtectVerdict::Failed(reason) = verdict {
            failures.push((review.path.clone(), reason));
        }
    }
    failures
}

/// The error recorded for a project skipped because the command failed. It is
/// not a run error: like a target read error, it skips the project before any
/// attempt.
pub fn failure_record(path: &Path, reason: &str, ts: SystemTime) -> ErrorRecord {
    ErrorRecord {
        id: 0,
        ts,
        category: "protect_command".to_string(),
        path: path.to_str().map(str::to_owned),
        message: format!("{reason}; project skipped as claimed"),
    }
}

/// Runs `command` (the program, then its arguments) once per project with the
/// project path appended, up to `CONCURRENCY` at a time, killing any run that
/// takes longer than `timeout`. An empty command releases every project.
pub fn protect_command_verdicts(
    command: &[String],
    projects: &[PathBuf],
    timeout: Duration,
) -> Vec<ProtectVerdict> {
    let mut verdicts = vec![ProtectVerdict::Released; projects.len()];
    let Some((program, args)) = command.split_first() else {
        return verdicts;
    };
    let mut running: Vec<(usize, Child, Instant)> = Vec::new();
    let mut next = 0;
    while next < projects.len() || !running.is_empty() {
        while running.len() < CONCURRENCY && next < projects.len() {
            match spawn(program, args, &projects[next]) {
                Ok(child) => running.push((next, child, Instant::now() + timeout)),
                Err(error) => {
                    verdicts[next] =
                        ProtectVerdict::Failed(format!("protect_command failed to start: {error}"))
                }
            }
            next += 1;
        }
        running.retain_mut(|(index, child, deadline)| match poll(child, *deadline) {
            Some(verdict) => {
                verdicts[*index] = verdict;
                false
            }
            None => true,
        });
        if !running.is_empty() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    verdicts
}

fn spawn(program: &str, args: &[String], project: &Path) -> std::io::Result<Child> {
    let mut command = Command::new(program);
    command
        .args(args)
        .arg(project)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own process group, so a timeout also kills anything it started.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command.spawn()
}

/// The run's verdict, or `None` while it is still running within its deadline.
fn poll(child: &mut Child, deadline: Instant) -> Option<ProtectVerdict> {
    let verdict = match child.try_wait() {
        Ok(Some(status)) => match status.code() {
            Some(0) => ProtectVerdict::Claimed,
            Some(10) => ProtectVerdict::Released,
            Some(code) => ProtectVerdict::Failed(format!("protect_command exited {code}")),
            None => ProtectVerdict::Failed("protect_command terminated by a signal".to_string()),
        },
        Ok(None) if Instant::now() < deadline => return None,
        Ok(None) => {
            kill(child);
            ProtectVerdict::Failed("protect_command timed out".to_string())
        }
        Err(error) => {
            kill(child);
            ProtectVerdict::Failed(format!("protect_command failed: {error}"))
        }
    };
    Some(verdict)
}

fn kill(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // The child leads its own process group (see `spawn`) and is not yet
        // reaped, so the group id cannot have been reused.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
