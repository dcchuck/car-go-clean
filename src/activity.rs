use anyhow::Result;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use sysinfo::System;

pub const ACTIVITY_MAX_AGE: Duration = Duration::from_secs(30);
/// One deadline shared by every `protect_command` run in a sample.
pub const PROTECT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// How many `protect_command` runs may be in flight at once.
pub const PROTECT_COMMAND_CONCURRENCY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitySignal {
    pub pid: u32,
    pub project_path: PathBuf,
    pub reason: String,
}

pub trait ProcessInspector {
    fn active_projects(&self, projects: &[PathBuf]) -> Result<Vec<ActivitySignal>>;

    /// A claim on one project that must be checked fresh at the final
    /// pre-spawn boundary instead of being served from a cached sample.
    fn fresh_claim(&self, _project: &Path) -> Option<ActivitySignal> {
        None
    }

    /// Projects an external check failed to answer for since the last call,
    /// with the reason, at most one per project. Each was treated as claimed.
    fn take_failures(&self) -> Vec<(PathBuf, String)> {
        Vec::new()
    }
}

pub struct ActivitySampler<'a, I: ProcessInspector + ?Sized> {
    inspector: &'a I,
    sampled_at: Option<SystemTime>,
    active: BTreeSet<PathBuf>,
}

impl<'a, I: ProcessInspector + ?Sized> ActivitySampler<'a, I> {
    pub fn new(inspector: &'a I) -> Self {
        Self {
            inspector,
            sampled_at: None,
            active: BTreeSet::new(),
        }
    }

    pub fn active_projects_at(
        &mut self,
        projects: &[PathBuf],
        now: SystemTime,
    ) -> Result<&BTreeSet<PathBuf>> {
        let refresh = self.sampled_at.is_none_or(|sampled_at| {
            now.duration_since(sampled_at)
                .map(|age| age > ACTIVITY_MAX_AGE)
                .unwrap_or(true)
        });
        if refresh {
            self.active = self
                .inspector
                .active_projects(projects)?
                .into_iter()
                .map(|signal| signal.project_path)
                .collect();
            self.sampled_at = Some(now);
        }
        Ok(&self.active)
    }

    /// Bypasses the sample cache; see `ProcessInspector::fresh_claim`.
    pub fn fresh_claim(&self, project: &Path) -> Option<ActivitySignal> {
        self.inspector.fresh_claim(project)
    }

    /// See `ProcessInspector::take_failures`.
    pub fn take_failures(&self) -> Vec<(PathBuf, String)> {
        self.inspector.take_failures()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopProcessInspector;

impl ProcessInspector for NoopProcessInspector {
    fn active_projects(&self, _projects: &[PathBuf]) -> Result<Vec<ActivitySignal>> {
        Ok(Vec::new())
    }
}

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

#[derive(Debug, Clone, Copy, Default)]
pub struct SysinfoProcessInspector;

impl ProcessInspector for SysinfoProcessInspector {
    fn active_projects(&self, projects: &[PathBuf]) -> Result<Vec<ActivitySignal>> {
        let system = System::new_all();
        let mut signals = Vec::new();

        for (pid, process) in system.processes() {
            let cwd = process.cwd();
            let args: Vec<PathBuf> = process
                .cmd()
                .iter()
                .map(|arg| PathBuf::from(arg.as_os_str()))
                .collect();

            signals.extend(activity_signals_for_process(
                pid.as_u32(),
                cwd,
                &args,
                projects,
            ));
        }

        Ok(signals)
    }
}

pub fn path_is_within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

pub fn process_matches_project(cwd: Option<&Path>, args: &[PathBuf], project: &Path) -> bool {
    if cwd.is_some_and(|cwd| path_is_within(cwd, project)) {
        return true;
    }

    let target = project.join("target");
    if args
        .iter()
        .any(|arg| argument_references_path(arg, project) || argument_references_path(arg, &target))
    {
        return true;
    }

    let Ok(canonical_project) = fs::canonicalize(project) else {
        return false;
    };
    if cwd
        .and_then(|cwd| fs::canonicalize(cwd).ok())
        .is_some_and(|cwd| path_is_within(&cwd, &canonical_project))
    {
        return true;
    }

    canonical_arguments_match_project(args, cwd, &canonical_project)
}

fn canonical_arguments_match_project(
    args: &[PathBuf],
    cwd: Option<&Path>,
    canonical_project: &Path,
) -> bool {
    args.iter().enumerate().any(|(index, arg)| {
        if canonical_argument_path(arg, cwd)
            .is_some_and(|arg| path_is_within(&arg, canonical_project))
        {
            return true;
        }
        if rust_option_argument_matches(arg, args.get(index + 1), cwd, canonical_project) {
            return true;
        }

        let Some(option) = arg.to_str() else {
            return false;
        };
        match option {
            "--manifest-path" | "--target-dir" | "--out-dir" => args
                .get(index + 1)
                .and_then(|value| split_path_option_value(value))
                .and_then(|value| canonicalize_argument_path(value, cwd))
                .is_some_and(|value| path_is_within(&value, canonical_project)),
            _ => false,
        }
    })
}

fn canonical_argument_path(arg: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = explicit_argument_path(arg).or_else(|| raw_argument_path(arg, cwd))?;
    canonicalize_argument_path(path, cwd)
}

fn canonicalize_argument_path(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    let mut path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd?.join(path)
    };
    let mut unresolved_suffix = Vec::<OsString>::new();
    loop {
        if let Ok(mut canonical) = fs::canonicalize(&path) {
            for component in unresolved_suffix.iter().rev() {
                canonical.push(component);
            }
            return Some(canonical);
        }
        unresolved_suffix.push(path.file_name()?.to_os_string());
        path = path.parent()?.to_path_buf();
    }
}

fn split_path_option_value(value: &Path) -> Option<&Path> {
    if value.as_os_str().is_empty() || value.to_str().is_some_and(|value| value.starts_with('-')) {
        return None;
    }
    Some(value)
}

fn rust_option_argument_matches(
    argument: &Path,
    next: Option<&PathBuf>,
    cwd: Option<&Path>,
    canonical_project: &Path,
) -> bool {
    #[cfg(unix)]
    {
        rust_option_argument_matches_unix(argument, next, cwd, canonical_project)
    }
    #[cfg(not(unix))]
    {
        rust_option_argument_matches_portable(argument, next, cwd, canonical_project)
    }
}

#[cfg(unix)]
fn rust_option_argument_matches_unix(
    argument: &Path,
    next: Option<&PathBuf>,
    cwd: Option<&Path>,
    canonical_project: &Path,
) -> bool {
    let argument = argument.as_os_str().as_bytes();
    match argument {
        b"-L" | b"--library-path" => next
            .and_then(|value| rust_library_search_path_bytes(value.as_os_str().as_bytes()))
            .is_some_and(|path| native_path_matches(path, cwd, canonical_project)),
        b"--extern" => next.is_some_and(|value| {
            nested_rust_bytes_match(
                value.as_os_str().as_bytes(),
                RustPathSyntax::Extern,
                cwd,
                canonical_project,
            )
        }),
        b"--emit" => next.is_some_and(|value| {
            nested_rust_bytes_match(
                value.as_os_str().as_bytes(),
                RustPathSyntax::Emit,
                cwd,
                canonical_project,
            )
        }),
        _ => {
            argument
                .strip_prefix(b"--library-path=")
                .or_else(|| argument.strip_prefix(b"-L"))
                .and_then(rust_library_search_path_bytes)
                .is_some_and(|path| native_path_matches(path, cwd, canonical_project))
                || argument.strip_prefix(b"--extern=").is_some_and(|value| {
                    nested_rust_bytes_match(value, RustPathSyntax::Extern, cwd, canonical_project)
                })
                || argument.strip_prefix(b"--emit=").is_some_and(|value| {
                    nested_rust_bytes_match(value, RustPathSyntax::Emit, cwd, canonical_project)
                })
                || argument
                    .strip_prefix(b"--manifest-path=")
                    .or_else(|| argument.strip_prefix(b"--target-dir="))
                    .or_else(|| argument.strip_prefix(b"--out-dir="))
                    .filter(|value| !value.is_empty() && !value.starts_with(b"-"))
                    .is_some_and(|path| native_path_matches(path, cwd, canonical_project))
        }
    }
}

#[cfg(unix)]
fn native_path_matches(path: &[u8], cwd: Option<&Path>, canonical_project: &Path) -> bool {
    canonicalize_argument_path(Path::new(OsStr::from_bytes(path)), cwd)
        .is_some_and(|path| path_is_within(&path, canonical_project))
}

#[cfg(unix)]
fn rust_library_search_path_bytes(value: &[u8]) -> Option<&[u8]> {
    if value.is_empty() || value.starts_with(b"-") {
        return None;
    }
    let Some(separator) = value.iter().position(|byte| *byte == b'=') else {
        return Some(value);
    };
    let kind = &value[..separator];
    let path = &value[separator + 1..];
    let valid_kind = matches!(
        kind,
        b"dependency" | b"crate" | b"native" | b"framework" | b"all"
    );
    (valid_kind && !path.is_empty()).then_some(path)
}

#[cfg(unix)]
fn nested_rust_bytes_match(
    value: &[u8],
    syntax: RustPathSyntax,
    cwd: Option<&Path>,
    canonical_project: &Path,
) -> bool {
    match syntax {
        RustPathSyntax::Extern => nested_rust_path_bytes(value, syntax)
            .is_some_and(|path| native_path_matches(path, cwd, canonical_project)),
        RustPathSyntax::Emit => value
            .split(|byte| *byte == b',')
            .filter_map(|value| nested_rust_path_bytes(value, syntax))
            .any(|path| native_path_matches(path, cwd, canonical_project)),
    }
}

#[cfg(unix)]
fn nested_rust_path_bytes(value: &[u8], syntax: RustPathSyntax) -> Option<&[u8]> {
    let separator = value.iter().position(|byte| *byte == b'=')?;
    let kind = &value[..separator];
    let path = &value[separator + 1..];
    let valid_kind = match syntax {
        RustPathSyntax::Extern => !kind.is_empty(),
        RustPathSyntax::Emit => matches!(
            kind,
            b"asm"
                | b"llvm-bc"
                | b"llvm-ir"
                | b"obj"
                | b"metadata"
                | b"link"
                | b"dep-info"
                | b"mir"
        ),
    };
    (valid_kind && !path.is_empty()).then_some(path)
}

#[cfg(not(unix))]
fn rust_option_argument_matches_portable(
    argument: &Path,
    next: Option<&PathBuf>,
    cwd: Option<&Path>,
    canonical_project: &Path,
) -> bool {
    let Some(argument) = argument.to_str() else {
        return false;
    };
    match argument {
        "-L" | "--library-path" => next
            .and_then(|value| split_path_option_value(value))
            .and_then(rust_library_search_path)
            .and_then(|value| canonicalize_argument_path(value, cwd))
            .is_some_and(|value| path_is_within(&value, canonical_project)),
        "--extern" => next.is_some_and(|value| {
            nested_rust_paths_match(value, RustPathSyntax::Extern, cwd, canonical_project)
        }),
        "--emit" => next.is_some_and(|value| {
            nested_rust_paths_match(value, RustPathSyntax::Emit, cwd, canonical_project)
        }),
        _ => {
            combined_rust_library_search_path(argument)
                .and_then(|value| canonicalize_argument_path(value, cwd))
                .is_some_and(|value| path_is_within(&value, canonical_project))
                || argument.strip_prefix("--extern=").is_some_and(|value| {
                    nested_rust_value_matches(value, RustPathSyntax::Extern, cwd, canonical_project)
                })
                || argument.strip_prefix("--emit=").is_some_and(|value| {
                    nested_rust_value_matches(value, RustPathSyntax::Emit, cwd, canonical_project)
                })
        }
    }
}

#[cfg(not(unix))]
fn rust_library_search_path(value: &Path) -> Option<&Path> {
    let Some(value_str) = value.to_str() else {
        return Some(value);
    };
    let Some((kind, path)) = value_str.split_once('=') else {
        return Some(value);
    };
    if !matches!(
        kind,
        "dependency" | "crate" | "native" | "framework" | "all"
    ) || path.is_empty()
    {
        return None;
    }
    Some(Path::new(path))
}

#[cfg(not(unix))]
fn combined_rust_library_search_path(argument: &str) -> Option<&Path> {
    let value = argument
        .strip_prefix("--library-path=")
        .or_else(|| argument.strip_prefix("-L"))?;
    let value = split_path_option_value(Path::new(value))?;
    rust_library_search_path(value)
}

#[derive(Clone, Copy)]
enum RustPathSyntax {
    Extern,
    Emit,
}

#[cfg(not(unix))]
fn nested_rust_paths_match(
    value: &Path,
    syntax: RustPathSyntax,
    cwd: Option<&Path>,
    canonical_project: &Path,
) -> bool {
    value
        .to_str()
        .is_some_and(|value| nested_rust_value_matches(value, syntax, cwd, canonical_project))
}

#[cfg(not(unix))]
fn nested_rust_value_matches(
    value: &str,
    syntax: RustPathSyntax,
    cwd: Option<&Path>,
    canonical_project: &Path,
) -> bool {
    let path_matches = |path: &Path| {
        canonicalize_argument_path(path, cwd)
            .is_some_and(|path| path_is_within(&path, canonical_project))
    };
    match syntax {
        RustPathSyntax::Extern => nested_rust_path(value, syntax).is_some_and(path_matches),
        RustPathSyntax::Emit => value
            .split(',')
            .filter_map(|value| nested_rust_path(value, syntax))
            .any(path_matches),
    }
}

#[cfg(not(unix))]
fn nested_rust_path(value: &str, syntax: RustPathSyntax) -> Option<&Path> {
    let (kind, path) = value.split_once('=')?;
    let valid_kind = match syntax {
        RustPathSyntax::Extern => !kind.is_empty(),
        RustPathSyntax::Emit => matches!(
            kind,
            "asm" | "llvm-bc" | "llvm-ir" | "obj" | "metadata" | "link" | "dep-info" | "mir"
        ),
    };
    if !valid_kind || path.is_empty() {
        return None;
    }
    Some(Path::new(path))
}

fn explicit_argument_path(arg: &Path) -> Option<&Path> {
    let arg = arg.to_str()?;
    if arg.starts_with("-L") || arg.starts_with("--library-path=") {
        return None;
    }
    let (option, value) = arg.split_once('=')?;
    if value.is_empty() {
        return None;
    }

    let path = Path::new(value);
    let known_path_option = matches!(option, "--manifest-path" | "--target-dir" | "--out-dir");
    let path_like_option_value = option.starts_with('-')
        && option.len() > 1
        && (path.is_absolute() || path.components().count() > 1);

    (known_path_option || path_like_option_value).then_some(path)
}

fn raw_argument_path<'a>(arg: &'a Path, cwd: Option<&Path>) -> Option<&'a Path> {
    if arg.is_absolute() || (cwd.is_some() && arg.components().count() > 1) {
        Some(arg)
    } else {
        None
    }
}

fn argument_references_path(arg: &Path, root: &Path) -> bool {
    if path_is_within(arg, root) {
        return true;
    }

    let arg = arg.to_string_lossy();
    let root = root.to_string_lossy();
    contains_path_prefix(&arg, &root)
}

fn contains_path_prefix(value: &str, root: &str) -> bool {
    if root.is_empty() {
        return false;
    }
    let mut rest = value;
    while let Some(offset) = rest.find(root) {
        let after = &rest[offset + root.len()..];
        if after
            .chars()
            .next()
            .is_none_or(|ch| ch == '/' || ch == '\\')
        {
            return true;
        }
        let advance = after.chars().next().map(char::len_utf8).unwrap_or(0);
        rest = &after[advance..];
    }
    false
}

pub fn activity_signals_for_process(
    pid: u32,
    cwd: Option<&Path>,
    args: &[PathBuf],
    projects: &[PathBuf],
) -> Vec<ActivitySignal> {
    projects
        .iter()
        .filter(|project| process_matches_project(cwd, args, project))
        .map(|project| ActivitySignal {
            pid,
            project_path: project.clone(),
            reason: "cwd or command references project".to_string(),
        })
        .collect()
}
