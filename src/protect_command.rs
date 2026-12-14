//! `protect_command`: an external program that can veto cleanup of a project.
//! See docs/configuration.md, "External protection command".

use crate::activity::{ActivitySignal, ProcessInspector};
use anyhow::Result;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// One deadline shared by every `protect_command` run in a sample.
pub const PROTECT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// How many `protect_command` runs may be in flight at once.
pub const PROTECT_COMMAND_CONCURRENCY: usize = 8;

/// Adds the claims of the configured `protect_command` to another inspector's
/// activity. The command runs once per project with the project path appended:
/// exit 0 claims the project, exit 1 leaves it alone, and anything else (a
/// spawn failure, another exit code, a signal or a timeout) claims it, so a
/// broken command fails closed. Those failures are kept for `take_failures`, so
/// a broken command is reported instead of looking like activity. The command
/// also runs fresh at the final pre-spawn check, so a claim made after review is
/// never missed.
pub struct ProtectCommandInspector<'a, I: ProcessInspector + ?Sized> {
    inner: &'a I,
    command: &'a [String],
    failures: RefCell<BTreeMap<PathBuf, String>>,
}

impl<'a, I: ProcessInspector + ?Sized> ProtectCommandInspector<'a, I> {
    pub fn new(inner: &'a I, command: &'a [String]) -> Self {
        Self {
            inner,
            command,
            failures: RefCell::new(BTreeMap::new()),
        }
    }

    fn claims(&self, projects: &[PathBuf]) -> Vec<ActivitySignal> {
        let Some((program, args)) = self.command.split_first() else {
            return Vec::new();
        };
        let verdicts = protect_command_verdicts(program, args, projects, PROTECT_COMMAND_TIMEOUT);
        let mut failures = self.failures.borrow_mut();
        projects
            .iter()
            .zip(verdicts)
            .filter_map(|(project, verdict)| {
                if let ProtectVerdict::Failed(reason) = &verdict {
                    failures
                        .entry(project.clone())
                        .or_insert_with(|| reason.clone());
                }
                verdict.claim_reason().map(|reason| ActivitySignal {
                    pid: 0,
                    project_path: project.clone(),
                    reason,
                })
            })
            .collect()
    }
}

impl<I: ProcessInspector + ?Sized> ProcessInspector for ProtectCommandInspector<'_, I> {
    fn active_projects(&self, projects: &[PathBuf]) -> Result<Vec<ActivitySignal>> {
        let mut signals = self.inner.active_projects(projects)?;
        signals.extend(self.claims(projects));
        Ok(signals)
    }

    fn fresh_claim(&self, project: &Path) -> Option<ActivitySignal> {
        self.inner
            .fresh_claim(project)
            .or_else(|| self.claims(&[project.to_path_buf()]).pop())
    }

    fn take_failures(&self) -> Vec<(PathBuf, String)> {
        let mut failures = self.inner.take_failures();
        failures.extend(self.failures.take());
        failures
    }
}

/// What one `protect_command` run said about a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtectVerdict {
    Released,
    Claimed,
    /// The command could not answer; the project is treated as claimed.
    Failed(String),
}

impl ProtectVerdict {
    pub fn claim_reason(&self) -> Option<String> {
        match self {
            Self::Released => None,
            Self::Claimed => Some("protect_command claimed project".to_string()),
            Self::Failed(reason) => Some(reason.clone()),
        }
    }
}

pub fn protect_command_claim(program: &str, args: &[String], project: &Path) -> Option<String> {
    protect_command_verdicts(
        program,
        args,
        &[project.to_path_buf()],
        PROTECT_COMMAND_TIMEOUT,
    )
    .pop()
    .and_then(|verdict| verdict.claim_reason())
}

/// Runs the command once per project, up to `PROTECT_COMMAND_CONCURRENCY` at a
/// time. All runs share one deadline, `timeout` from now (the inspector uses
/// `PROTECT_COMMAND_TIMEOUT`), so a hung command delays a sample by that long at
/// most: a run still going at the deadline is killed, and a run not yet started
/// never starts. Both fail.
pub fn protect_command_verdicts(
    program: &str,
    args: &[String],
    projects: &[PathBuf],
    timeout: Duration,
) -> Vec<ProtectVerdict> {
    let deadline = Instant::now() + timeout;
    let mut verdicts: Vec<Option<ProtectVerdict>> = vec![None; projects.len()];
    let mut running: Vec<(usize, Child)> = Vec::new();
    let mut next = 0;
    loop {
        let timed_out = Instant::now() >= deadline;
        while !timed_out && running.len() < PROTECT_COMMAND_CONCURRENCY && next < projects.len() {
            match spawn_protect_command(program, args, &projects[next]) {
                Ok(child) => running.push((next, child)),
                Err(error) => {
                    verdicts[next] = Some(ProtectVerdict::Failed(format!(
                        "protect_command failed to start: {error}"
                    )))
                }
            }
            next += 1;
        }
        if running.is_empty() {
            break;
        }
        running.retain_mut(|(index, child)| {
            let verdict = match child.try_wait() {
                Ok(Some(status)) => match status.code() {
                    Some(0) => ProtectVerdict::Claimed,
                    Some(1) => ProtectVerdict::Released,
                    Some(code) => ProtectVerdict::Failed(format!("protect_command exited {code}")),
                    None => {
                        ProtectVerdict::Failed("protect_command terminated by a signal".to_string())
                    }
                },
                Ok(None) if !timed_out => return true,
                Ok(None) => {
                    kill_protect_command(child);
                    ProtectVerdict::Failed("protect_command timed out".to_string())
                }
                Err(error) => {
                    kill_protect_command(child);
                    ProtectVerdict::Failed(format!("protect_command failed: {error}"))
                }
            };
            verdicts[*index] = Some(verdict);
            false
        });
        if !running.is_empty() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    verdicts
        .into_iter()
        .map(|verdict| {
            verdict
                .unwrap_or_else(|| ProtectVerdict::Failed("protect_command timed out".to_string()))
        })
        .collect()
}

fn spawn_protect_command(program: &str, args: &[String], project: &Path) -> std::io::Result<Child> {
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

fn kill_protect_command(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(child.id()) {
        // The child leads its own process group (see `spawn_protect_command`).
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
