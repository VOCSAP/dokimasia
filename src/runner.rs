use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::contract::ExitCode;
use crate::resources::ResourceSnapshot;

/// Bytes of combined stdout and stderr kept in a step log; the rest is drained and dropped.
pub const LOG_LIMIT: u64 = 2 * 1024 * 1024;

const POLL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvPolicy {
    pub inherit: bool,
    pub purge_prefixes: Vec<String>,
    pub purge_exact: Vec<String>,
    pub set: Vec<(OsString, OsString)>,
}

/// Never inherited by a child, whatever the policy: they point git at another repository or
/// index, or dokimasia at another state directory.
pub const RESERVED_PREFIXES: [&str; 2] = ["GIT_", "DOKIMASIA_"];

/// Whether `key` starts with a reserved prefix, in any letter case.
pub fn reserved(key: &str) -> bool {
    RESERVED_PREFIXES.iter().any(|prefix| {
        key.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

impl EnvPolicy {
    /// The child environment built from `parent`: inherited minus reserved and purged keys,
    /// then `set`. Only the caller's own `set` may carry a reserved key.
    pub fn resolve(
        &self,
        parent: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = if self.inherit {
            parent
                .into_iter()
                .filter(|(key, _)| !reserved(&key.to_string_lossy()) && !self.purged(key))
                .collect()
        } else {
            Vec::new()
        };
        for (key, value) in &self.set {
            env.retain(|(existing, _)| !same_key(existing, key));
            env.push((key.clone(), value.clone()));
        }
        env
    }

    /// Makes `keys` neither inherited nor set.
    pub(crate) fn unset(&mut self, keys: &[&str]) {
        self.set.retain(|(set, _)| {
            let set = set.to_string_lossy();
            !keys.iter().any(|key| key_eq(&set, key))
        });
        self.purge_exact
            .extend(keys.iter().map(|key| key.to_string()));
    }

    fn purged(&self, key: &OsStr) -> bool {
        let key = key.to_string_lossy();
        self.purge_prefixes.iter().any(|prefix| {
            key.get(..prefix.len())
                .is_some_and(|head| key_eq(head, prefix))
        }) || self.purge_exact.iter().any(|exact| key_eq(&key, exact))
    }
}

/// Windows environment names are case-insensitive: `Path` and `PATH` are one variable.
fn key_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn same_key(a: &OsStr, b: &OsStr) -> bool {
    key_eq(&a.to_string_lossy(), &b.to_string_lossy())
}

fn lookup<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(k, _)| key_eq(&k.to_string_lossy(), key))
        .map(|(_, v)| v.as_os_str())
}

/// A project command: argv without any shell, `cwd` set at process creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: EnvPolicy,
    pub timeout: Option<Duration>,
    pub output: Output,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    Discard,
    /// Combined stdout and stderr in one new file, truncated at `LOG_LIMIT`. Any entry already
    /// at the path, a link included, fails the run with `SpawnFailed`.
    Log(PathBuf),
    /// stdout and stderr in two new files, each truncated at `LOG_LIMIT`. Any entry already at
    /// either path, a link included, fails the run with `SpawnFailed`.
    Split {
        stdout: PathBuf,
        stderr: PathBuf,
    },
    /// stdout and stderr kept apart in memory, each truncated at `limit` bytes.
    Capture {
        limit: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Exited { code: i32 },
    TimedOut,
    Interrupted,
    SpawnFailed { reason: String },
}

impl Outcome {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Outcome::Exited { code: 0 } => ExitCode::Green,
            Outcome::Exited { .. } => ExitCode::Red,
            Outcome::TimedOut | Outcome::Interrupted => ExitCode::Interrupted,
            Outcome::SpawnFailed { .. } => ExitCode::Environment,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub outcome: Outcome,
    pub duration: Duration,
    pub log_truncated: bool,
    pub pid: Option<u32>,
    /// Cost of this command's process tree, including descendants that already exited.
    pub resources: Result<ResourceSnapshot, String>,
    /// The observed peak reached the hard job memory limit.
    pub memory_limit_hit: bool,
    /// Filled by `Output::Capture` only.
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub capture_truncated: bool,
    /// Names each log the system refused to remove after the resume was refused.
    pub cleanup_error: Option<String>,
}

/// Shared cancellation flag; cancelling kills the whole process tree of a running step.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>, Option<Box<Cancel>>);

impl Cancel {
    pub fn new() -> Self {
        Cancel::default()
    }

    /// A flag that is raised as soon as this one is, and can be raised without raising this one.
    pub(crate) fn child(&self) -> Cancel {
        Cancel(Arc::default(), Some(Box::new(self.clone())))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst) || self.1.as_ref().is_some_and(|p| p.is_cancelled())
    }

    /// The flag a console Ctrl-C or Ctrl-Break raises instead of ending the process, so the
    /// command can stop its children and exit 130. Every call returns the same flag. Outside
    /// Windows nothing raises it yet.
    ///
    /// A Ctrl-C that the parent made this process ignore stays ignored, as a signal ignored
    /// at entry stays ignored under `nohup`: a run in the background does not die of a Ctrl-C
    /// meant for another program. Ctrl-Break is not subject to that flag and always cancels.
    pub fn on_console_interrupt() -> Result<Cancel, String> {
        let cancel = INTERRUPT.get_or_init(Cancel::new).clone();
        interrupt::install()?;
        Ok(cancel)
    }
}

static INTERRUPT: OnceLock<Cancel> = OnceLock::new();

#[cfg(windows)]
mod interrupt {
    use std::sync::OnceLock;

    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::core::BOOL;

    use super::INTERRUPT;

    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

    unsafe extern "system" fn handler(event: u32) -> BOOL {
        match (event, INTERRUPT.get()) {
            (CTRL_C_EVENT | CTRL_BREAK_EVENT, Some(cancel)) => {
                cancel.cancel();
                1
            }
            _ => 0,
        }
    }

    pub fn install() -> Result<(), String> {
        INSTALLED
            .get_or_init(|| {
                // SAFETY: `handler` is a plain function that lives as long as the process.
                if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
                    Err(format!(
                        "SetConsoleCtrlHandler failed: {}",
                        std::io::Error::last_os_error()
                    ))
                } else {
                    Ok(())
                }
            })
            .clone()
    }
}

#[cfg(not(windows))]
mod interrupt {
    pub fn install() -> Result<(), String> {
        Ok(())
    }
}

/// Resolves `name` over PATH x PATHEXT. Windows `Command` only appends `.exe`, so a bare
/// `npm` (an extensionless shell script next to `npm.cmd`) would otherwise not be found.
/// A path with a directory part is made absolute against `cwd`, the directory the child
/// starts in, and only that file is accepted.
pub fn resolve_program(
    name: &OsStr,
    cwd: &Path,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.is_absolute() || candidate.components().count() > 1 {
        let absolute = std::path::absolute(cwd.join(candidate)).ok()?;
        return absolute.is_file().then_some(absolute);
    }
    let name_text = name.to_string_lossy();
    let extensions: Vec<String> = if cfg!(windows) {
        pathext
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|ext| !ext.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    let lower = name_text.to_ascii_lowercase();
    let has_extension = extensions
        .iter()
        .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()));
    // A relative or empty entry would resolve against the current directory: a program
    // planted in the checkout could then shadow a tool.
    for dir in std::env::split_paths(path?).filter(|dir| dir.is_absolute()) {
        if has_extension || !cfg!(windows) {
            let direct = dir.join(name);
            if direct.is_file() {
                return Some(direct);
            }
            continue;
        }
        for ext in &extensions {
            let found = dir.join(format!("{name_text}{ext}"));
            if found.is_file() {
                return Some(found);
            }
        }
    }
    None
}

/// The file `run` would launch for `program` under `env`, a program with a directory part
/// being judged from `base`.
pub fn resolve_in_env(program: &OsStr, base: &Path, env: &EnvPolicy) -> Option<PathBuf> {
    let env = env.resolve(std::env::vars_os());
    resolve_program(program, base, lookup(&env, "PATH"), lookup(&env, "PATHEXT"))
}

fn is_batch(program: &Path) -> bool {
    program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

enum Target {
    File(File),
    Memory(Vec<u8>),
}

/// Bounded destination of one or both output streams; the excess is drained and dropped so
/// the child never blocks on a full pipe.
struct Sink {
    target: Target,
    limit: u64,
    written: u64,
    truncated: bool,
}

impl Sink {
    fn new(target: Target, limit: u64) -> Arc<Mutex<Sink>> {
        Arc::new(Mutex::new(Sink {
            target,
            limit,
            written: 0,
            truncated: false,
        }))
    }

    fn push(&mut self, bytes: &[u8]) {
        let room = self.limit.saturating_sub(self.written) as usize;
        let kept = bytes.len().min(room);
        let stored = match &mut self.target {
            Target::File(file) => file.write_all(&bytes[..kept]).is_ok(),
            Target::Memory(buffer) => {
                buffer.extend_from_slice(&bytes[..kept]);
                true
            }
        };
        if stored {
            self.written += kept as u64;
        }
        if kept < bytes.len() {
            self.truncated = true;
        }
    }

    fn finish(sink: Arc<Mutex<Sink>>) -> (Vec<u8>, bool) {
        let mut sink = sink.lock().unwrap_or_else(|e| e.into_inner());
        let truncated = sink.truncated;
        match std::mem::replace(&mut sink.target, Target::Memory(Vec::new())) {
            Target::Memory(buffer) => (buffer, truncated),
            Target::File(_) => (Vec::new(), truncated),
        }
    }
}

fn pump(mut source: impl Read + Send + 'static, sink: Arc<Mutex<Sink>>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match source.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(&buffer[..read]),
            }
        }
    })
}

/// Runs `spec` with every descendant confined: on Windows a kill-on-close Job Object,
/// elsewhere a process group. Never panics on a launch problem: it becomes `SpawnFailed`.
/// A command cancelled, or past `spec.timeout`, before its child could run never runs, and has
/// no `pid`. A command that never started leaves none of the logs this call created; one the
/// system refuses to remove is named in the failure reason, or in `cleanup_error`.
///
/// On Windows the first call that attempts a launch irreversibly puts the calling process in
/// a kill-on-close Job Object: every process the caller creates afterwards, outside this
/// function too, inherits that job and dies with the caller.
pub fn run(spec: &Spec, cancel: &Cancel) -> Run {
    run_with_limit(spec, cancel, None, None)
}

/// `run`, ended by `deadline` as well as by `spec.timeout`. A child that could not run before
/// the deadline never runs: the outcome is `TimedOut`, with no `pid`.
pub fn run_until(spec: &Spec, cancel: &Cancel, deadline: Option<Instant>) -> Run {
    run_with_limit(spec, cancel, None, deadline)
}

/// Runs `spec` with a hard aggregate committed-memory limit for its process tree.
#[cfg(windows)]
pub fn run_with_memory_limit(spec: &Spec, cancel: &Cancel, bytes: u64) -> Run {
    run_with_limit(spec, cancel, Some(bytes), None)
}

fn new_log(path: &Path) -> Result<File, String> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(format!(
            "log {} already exists: refused, it may be a link to another file",
            path.display()
        )),
        Err(e) => Err(format!("cannot create log {}: {e}", path.display())),
    }
}

/// Removes logs created for a command that never started and names those that stay.
/// Their handles must be closed: on Windows an open file keeps its name after its removal.
fn remove_logs(created: &[&PathBuf]) -> Option<String> {
    let left: Vec<String> = created
        .iter()
        .filter_map(|path| match std::fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Some(format!("{} is left behind: {e}", path.display()))
            }
            _ => None,
        })
        .collect();
    (!left.is_empty()).then(|| left.join("; "))
}

fn run_with_limit(
    spec: &Spec,
    cancel: &Cancel,
    memory_limit: Option<u64>,
    deadline: Option<Instant>,
) -> Run {
    let started = Instant::now();
    let past_deadline = || deadline.is_some_and(|at| Instant::now() >= at);
    let unstarted = |outcome: Outcome| Run {
        outcome,
        duration: started.elapsed(),
        log_truncated: false,
        pid: None,
        resources: Err("command was not started".to_string()),
        memory_limit_hit: false,
        stdout: Vec::new(),
        stderr: Vec::new(),
        capture_truncated: false,
        cleanup_error: None,
    };
    let failed = |reason: String| unstarted(Outcome::SpawnFailed { reason });
    let failed_leaving = |reason: String, left: Option<String>| {
        failed(match left {
            Some(left) => format!("{reason}; {left}"),
            None => reason,
        })
    };
    if past_deadline() {
        return unstarted(Outcome::TimedOut);
    }
    let Some((program, args)) = spec.argv.split_first() else {
        return failed("empty argv".to_string());
    };
    let env = spec.env.resolve(std::env::vars_os());
    let Some(resolved) = resolve_program(
        program,
        &spec.cwd,
        lookup(&env, "PATH"),
        lookup(&env, "PATHEXT"),
    ) else {
        return failed(format!("program not found: {}", program.to_string_lossy()));
    };
    if is_batch(&resolved)
        && args
            .iter()
            .any(|arg| arg.to_string_lossy().contains(['\n', '\r']))
    {
        return failed("argument with a line break refused for a batch file".to_string());
    }

    let mut command = Command::new(&resolved);
    command
        .args(args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null());
    let (out_sink, err_sink) = match &spec.output {
        Output::Discard => (None, None),
        Output::Log(path) => match new_log(path) {
            Ok(file) => {
                let log = Sink::new(Target::File(file), LOG_LIMIT);
                (Some(Arc::clone(&log)), Some(log))
            }
            Err(reason) => return failed(reason),
        },
        Output::Split { stdout, stderr } => {
            let out = match new_log(stdout) {
                Ok(file) => file,
                Err(reason) => return failed(reason),
            };
            let err = match new_log(stderr) {
                Ok(file) => file,
                Err(reason) => {
                    drop(out);
                    return failed_leaving(reason, remove_logs(&[stdout]));
                }
            };
            (
                Some(Sink::new(Target::File(out), LOG_LIMIT)),
                Some(Sink::new(Target::File(err), LOG_LIMIT)),
            )
        }
        Output::Capture { limit } => (
            Some(Sink::new(Target::Memory(Vec::new()), *limit as u64)),
            Some(Sink::new(Target::Memory(Vec::new()), *limit as u64)),
        ),
    };
    if out_sink.is_some() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }

    let timed_out =
        || spec.timeout.is_some_and(|limit| started.elapsed() >= limit) || past_deadline();
    let may_start = || !cancel.is_cancelled() && !timed_out();
    // Reaching this point means this call created every log that `spec.output` names.
    let created: Vec<&PathBuf> = match &spec.output {
        Output::Log(path) => vec![path],
        Output::Split { stdout, stderr } => vec![stdout, stderr],
        Output::Discard | Output::Capture { .. } => Vec::new(),
    };
    let mut confined = match confine::spawn(&mut command, memory_limit, may_start) {
        Ok(Some(confined)) => confined,
        Ok(None) => {
            drop((out_sink, err_sink));
            let mut run = unstarted(if cancel.is_cancelled() {
                Outcome::Interrupted
            } else {
                Outcome::TimedOut
            });
            run.cleanup_error = remove_logs(&created);
            return run;
        }
        Err(reason) => {
            drop((out_sink, err_sink));
            return failed_leaving(reason, remove_logs(&created));
        }
    };
    let pid = confined.child.id();
    let mut readers = Vec::new();
    if let (Some(out_sink), Some(err_sink)) = (&out_sink, &err_sink) {
        if let Some(out) = confined.child.stdout.take() {
            readers.push(pump(out, Arc::clone(out_sink)));
        }
        if let Some(err) = confined.child.stderr.take() {
            readers.push(pump(err, Arc::clone(err_sink)));
        }
    }

    let outcome = loop {
        match confined.child.try_wait() {
            Ok(Some(status)) => {
                break Outcome::Exited {
                    code: status.code().unwrap_or(-1),
                };
            }
            Ok(None) => {}
            Err(e) => {
                confined.terminate();
                break Outcome::SpawnFailed {
                    reason: format!("cannot wait for the process: {e}"),
                };
            }
        }
        if cancel.is_cancelled() {
            confined.terminate();
            break Outcome::Interrupted;
        }
        if timed_out() {
            confined.terminate();
            break Outcome::TimedOut;
        }
        thread::sleep(POLL);
    };
    let _ = confined.child.wait();
    let resources = confined.resources();
    let memory_limit_hit = memory_limit.is_some_and(|limit| {
        resources
            .as_ref()
            .is_ok_and(|snapshot| snapshot.peak_memory_bytes >= limit)
    });
    confined.close();
    for reader in readers {
        let _ = reader.join();
    }
    let (stdout, out_truncated) = out_sink.map(Sink::finish).unwrap_or_default();
    let (stderr, err_truncated) = err_sink.map(Sink::finish).unwrap_or_default();
    let is_log = matches!(spec.output, Output::Log(_) | Output::Split { .. });
    Run {
        outcome,
        duration: started.elapsed(),
        log_truncated: is_log && (out_truncated || err_truncated),
        pid: Some(pid),
        resources,
        memory_limit_hit,
        stdout,
        stderr,
        capture_truncated: !is_log && (out_truncated || err_truncated),
        cleanup_error: None,
    }
}

#[cfg(windows)]
const NO_COMMAND_YET: &str = "no command has been run yet";

pub(crate) fn own_usage() -> Result<ResourceSnapshot, String> {
    #[cfg(all(test, windows))]
    match forced_counter::get() {
        Some(forced_counter::Counter::NoCommandYet) => {
            return Err(NO_COMMAND_YET.to_string());
        }
        Some(forced_counter::Counter::Failing) => return Err("the counter failed".to_string()),
        None => {}
    }
    confine::own_usage()
}

/// Whether a command was run, or tried, so that `own_usage` has something to read.
pub(crate) fn counting_started() -> bool {
    #[cfg(all(test, windows))]
    if let Some(forced) = forced_counter::get() {
        return matches!(forced, forced_counter::Counter::Failing);
    }
    confine::counting_started()
}

/// What the counter of this process reports, forced on the calling thread alone: the real one
/// is set once per process, so tests of one process would otherwise depend on each other.
#[cfg(all(test, windows))]
pub(crate) mod forced_counter {
    use std::cell::Cell;

    #[derive(Clone, Copy)]
    pub enum Counter {
        NoCommandYet,
        Failing,
    }

    thread_local! {
        static FORCED: Cell<Option<Counter>> = const { Cell::new(None) };
    }

    pub fn get() -> Option<Counter> {
        FORCED.with(Cell::get)
    }

    /// Holds `counter` until dropped, then gives back the value it replaced.
    pub struct Forced(Option<Counter>);

    pub fn force(counter: Counter) -> Forced {
        Forced(FORCED.with(|forced| forced.replace(Some(counter))))
    }

    impl Drop for Forced {
        fn drop(&mut self) {
            FORCED.with(|forced| forced.set(self.0));
        }
    }
}

#[cfg(windows)]
mod confine {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECTINFOCLASS,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, GetCurrentProcess, OpenThread, ResumeThread,
        THREAD_SUSPEND_RESUME,
    };

    use crate::resources::ResourceSnapshot;

    struct OwnedHandle(HANDLE);

    // SAFETY: a kernel handle belongs to the process, not to the thread that opened it.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: the calls made through a shared handle are thread safe.
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: the handle was returned open by a Win32 call and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub struct Confined {
        pub child: Child,
        job: Option<OwnedHandle>,
    }

    impl Confined {
        pub fn terminate(&self) {
            if let Some(job) = &self.job {
                // SAFETY: valid job handle owned by `self`.
                unsafe { TerminateJobObject(job.0, 1) };
            }
        }

        pub fn resources(&self) -> Result<ResourceSnapshot, String> {
            self.job
                .as_ref()
                .ok_or_else(|| "command job is closed".to_string())
                .and_then(job_usage)
        }

        /// Closing the only job handle kills every process still in the job.
        pub fn close(&mut self) {
            self.job.take();
        }
    }

    fn os_error(call: &str) -> String {
        // SAFETY: reads the calling thread's last-error value.
        format!("{call} failed: os error {}", unsafe { GetLastError() })
    }

    /// Null security attributes: the job handle is never inherited by a child.
    /// No `BREAKAWAY_OK`: a descendant cannot leave the job.
    fn create_job(memory_limit: Option<u64>) -> Result<OwnedHandle, String> {
        // SAFETY: null name and attributes.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(os_error("CreateJobObjectW"));
        }
        let job = OwnedHandle(job);
        // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a valid value with no limit set.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(bytes) = memory_limit {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.JobMemoryLimit = usize::try_from(bytes)
                .map_err(|_| format!("job memory limit {bytes} does not fit this platform"))?;
        }
        // SAFETY: `info` is the structure the information class names, with its exact size.
        let set = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set == 0 {
            return Err(os_error("SetInformationJobObject"));
        }
        Ok(job)
    }

    fn resume(pid: u32) -> Result<(), String> {
        // SAFETY: the snapshot handle is owned below; `entry.dwSize` is set before the first read.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(os_error("CreateToolhelp32Snapshot"));
            }
            let snapshot = OwnedHandle(snapshot);
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut resumed = 0;
            let mut more = Thread32First(snapshot.0, &mut entry);
            while more != 0 {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if thread.is_null() {
                        return Err(os_error("OpenThread"));
                    }
                    let thread = OwnedHandle(thread);
                    if ResumeThread(thread.0) == u32::MAX {
                        return Err(os_error("ResumeThread"));
                    }
                    resumed += 1;
                }
                more = Thread32Next(snapshot.0, &mut entry);
            }
            if resumed == 0 {
                return Err(format!("no thread of process {pid} to resume"));
            }
        }
        Ok(())
    }

    /// The job this process is in. A static is never dropped: the handle stays open, since
    /// closing it ends this process.
    static OWN_JOB: OnceLock<Result<OwnedHandle, String>> = OnceLock::new();

    /// Puts this process in a kill-on-close job, once: a child is then born in a job that ends
    /// with its parent, even before it joins its own.
    fn confine_own_process() -> Result<(), String> {
        OWN_JOB
            .get_or_init(|| {
                let job = create_job(None)?;
                // SAFETY: the job handle is valid and the pseudo handle names this process.
                if unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) } == 0 {
                    return Err(os_error("AssignProcessToJobObject on this process"));
                }
                Ok(job)
            })
            .as_ref()
            .map(|_| ())
            .map_err(Clone::clone)
    }

    /// `T` must be the plain-data structure that `class` names.
    unsafe fn query<T>(job: &OwnedHandle, class: JOBOBJECTINFOCLASS) -> Result<T, String> {
        // SAFETY: the caller names a structure for which all zeros is a valid value.
        let mut info: T = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open and `info` is writable for exactly the size given.
        let read = unsafe {
            QueryInformationJobObject(
                job.0,
                class,
                (&mut info as *mut T).cast(),
                size_of::<T>() as u32,
                null_mut(),
            )
        };
        if read == 0 {
            return Err(os_error("QueryInformationJobObject"));
        }
        Ok(info)
    }

    fn job_usage(job: &OwnedHandle) -> Result<ResourceSnapshot, String> {
        // SAFETY: each structure is the one its information class names.
        let (limits, accounting) = unsafe {
            (
                query::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>(
                    job,
                    JobObjectExtendedLimitInformation,
                )?,
                query::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>(
                    job,
                    JobObjectBasicAccountingInformation,
                )?,
            )
        };
        let ticks = |count: i64| Duration::from_nanos(count as u64 * 100);
        Ok(ResourceSnapshot {
            peak_memory_bytes: limits.PeakJobMemoryUsed as u64,
            cpu_user: ticks(accounting.TotalUserTime),
            cpu_kernel: ticks(accounting.TotalKernelTime),
        })
    }

    pub fn counting_started() -> bool {
        OWN_JOB.get().is_some()
    }

    /// The job of this process also accounts for the jobs nested in it, one per command.
    pub fn own_usage() -> Result<ResourceSnapshot, String> {
        let job = match OWN_JOB.get() {
            Some(Ok(job)) => job,
            Some(Err(reason)) => return Err(reason.clone()),
            None => return Err(super::NO_COMMAND_YET.to_string()),
        };
        job_usage(job)
    }

    /// Test injection point, between the spawn of a child and its job assignment.
    #[cfg(test)]
    pub static AFTER_SPAWN: OnceLock<fn(u32)> = OnceLock::new();

    /// The child is created suspended and joins the job before its first instruction, so
    /// nothing it starts can escape. Stable `Command` exposes no job attribute list, and
    /// building the command line by hand would lose its batch-file argument escaping.
    /// `may_start` is asked last, while the child is still suspended: `Ok(None)` when it says no.
    pub fn spawn(
        command: &mut Command,
        memory_limit: Option<u64>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<Option<Confined>, String> {
        confine_own_process()?;
        let job = create_job(memory_limit)?;
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        #[cfg(test)]
        if let Some(hook) = AFTER_SPAWN.get() {
            hook(child.id());
        }
        // SAFETY: both handles are valid; the child handle is owned by `child`.
        let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
        let started = if assigned == 0 {
            Err(os_error("AssignProcessToJobObject"))
        } else if may_start() {
            resume(child.id()).map(|()| true)
        } else {
            Ok(false)
        };
        if !matches!(started, Ok(true)) {
            let _ = child.kill();
            let _ = child.wait();
            return started.map(|_| None);
        }
        Ok(Some(Confined {
            child,
            job: Some(job),
        }))
    }
}

#[cfg(not(windows))]
mod confine {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    use crate::resources::ResourceSnapshot;

    pub struct Confined {
        pub child: Child,
        group_open: bool,
    }

    pub fn own_usage() -> Result<ResourceSnapshot, String> {
        Err("resources are not measured on this platform".to_string())
    }

    pub fn counting_started() -> bool {
        false
    }

    impl Confined {
        pub fn terminate(&self) {
            self.kill_group();
        }

        pub fn resources(&self) -> Result<ResourceSnapshot, String> {
            Err("resources are not measured on this platform".to_string())
        }

        /// After a normal exit the leader is already reaped, since std offers no wait that
        /// leaves it a zombie. The group id stays reserved while a member lives; once the
        /// group is empty the id may be reused, and this kill could then reach a newer group.
        pub fn close(&mut self) {
            if self.group_open {
                self.kill_group();
                self.group_open = false;
            }
        }

        fn kill_group(&self) {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", self.child.id())])
                .output();
        }
    }

    /// The child leads a new process group; killing the group reaches its descendants.
    /// `Ok(None)`, with nothing launched, when `may_start` says no.
    pub fn spawn(
        command: &mut Command,
        _memory_limit: Option<u64>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<Option<Confined>, String> {
        if !may_start() {
            return Ok(None);
        }
        command.process_group(0);
        let child = command.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        Ok(Some(Confined {
            child,
            group_open: true,
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn os(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    #[test]
    fn unset_keys_are_neither_inherited_nor_set() {
        let mut policy = EnvPolicy {
            inherit: true,
            set: vec![("Marker".into(), "1".into())],
            ..EnvPolicy::default()
        };
        policy.unset(&[if cfg!(windows) { "MARKER" } else { "Marker" }]);
        let parent = [("Marker".into(), "2".into()), ("Kept".into(), "3".into())];
        assert_eq!(policy.resolve(parent), [("Kept".into(), "3".into())]);
    }

    #[test]
    fn env_policy_purges_prefixes_and_exact_keys_then_sets() {
        let policy = EnvPolicy {
            inherit: true,
            purge_prefixes: vec!["SECRET_".into()],
            purge_exact: vec!["DROP_ME".into()],
            set: os(&[("CI", "true")]),
        };
        let env = policy.resolve(os(&[
            ("SECRET_TOKEN", "x"),
            ("DROP_ME", "y"),
            ("KEEP", "z"),
            ("CI", "false"),
        ]));
        assert_eq!(env, os(&[("KEEP", "z"), ("CI", "true")]));
    }

    #[test]
    fn empty_and_relative_path_entries_are_ignored() {
        // Unit tests run from the package root, which holds Cargo.toml.
        for path in [".", "", ";."] {
            let found = resolve_program(
                OsStr::new("Cargo.toml"),
                Path::new("."),
                Some(OsStr::new(path)),
                Some(OsStr::new(".TOML")),
            );
            assert_eq!(found, None, "PATH {path:?} resolved {found:?}");
        }
    }

    #[test]
    fn env_policy_without_inherit_keeps_only_set() {
        let policy = EnvPolicy {
            inherit: false,
            set: os(&[("A", "1")]),
            ..EnvPolicy::default()
        };
        assert_eq!(policy.resolve(os(&[("B", "2")])), os(&[("A", "1")]));
    }

    #[cfg(windows)]
    #[test]
    fn env_keys_compare_case_insensitively_on_windows() {
        let policy = EnvPolicy {
            inherit: true,
            purge_prefixes: vec!["secret_".into()],
            set: os(&[("PATH", "new")]),
            ..EnvPolicy::default()
        };
        let env = policy.resolve(os(&[("Secret_Token", "x"), ("Path", "old")]));
        assert_eq!(env, os(&[("PATH", "new")]));
    }

    #[test]
    fn outcomes_map_to_contract_exit_codes() {
        assert_eq!(Outcome::Exited { code: 0 }.exit_code().code(), 0);
        assert_eq!(Outcome::Exited { code: 7 }.exit_code().code(), 1);
        assert_eq!(Outcome::TimedOut.exit_code().code(), 130);
        assert_eq!(Outcome::Interrupted.exit_code().code(), 130);
        assert_eq!(
            Outcome::SpawnFailed {
                reason: String::new()
            }
            .exit_code()
            .code(),
            3
        );
    }

    #[cfg(windows)]
    const DIE_AT_SPAWN: &str = "DOKIMASIA_UNIT_DIE_AT_SPAWN";

    /// Ends the parent at the worst moment, after naming the child it leaves.
    #[cfg(windows)]
    fn die_before_the_job_assignment(pid: u32) {
        let created = crate::state::process_created(pid).unwrap();
        let named = std::env::var_os(DIE_AT_SPAWN).unwrap();
        std::fs::write(named, format!("{pid} {created}")).unwrap();
        std::process::exit(0);
    }

    /// The test binary runs this test again as the parent that dies.
    #[cfg(windows)]
    #[test]
    fn a_parent_dead_before_the_job_assignment_leaves_no_child() {
        if std::env::var_os(DIE_AT_SPAWN).is_some() {
            confine::AFTER_SPAWN
                .set(die_before_the_job_assignment)
                .unwrap();
            let spec = Spec {
                argv: ["ping", "-n", "60", "127.0.0.1"]
                    .map(OsString::from)
                    .to_vec(),
                cwd: std::env::temp_dir(),
                env: EnvPolicy {
                    inherit: true,
                    ..EnvPolicy::default()
                },
                timeout: None,
                output: Output::Discard,
            };
            let run = run(&spec, &Cancel::new());
            panic!("the parent survived its spawn: {:?}", run.outcome);
        }
        let named =
            std::env::temp_dir().join(format!("dokimasia-unit-{}-orphan", std::process::id()));
        let parent = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runner::tests::a_parent_dead_before_the_job_assignment_leaves_no_child",
            ])
            .env(DIE_AT_SPAWN, &named)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(parent.success(), "{parent}");
        let left = std::fs::read_to_string(&named).unwrap();
        std::fs::remove_file(&named).unwrap();
        let (pid, created) = left.split_once(' ').unwrap();
        let (pid, created) = (pid.parse().unwrap(), created.parse().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while crate::state::process_alive(pid, Some(created)) {
            if Instant::now() >= deadline {
                let _ = Command::new("taskkill")
                    .args(["/F", "/PID", &pid.to_string()])
                    .status();
                panic!("child {pid} outlived its parent");
            }
            thread::sleep(POLL);
        }
    }

    /// The test binary runs this test again, alone: the counter of a process is set once.
    #[cfg(windows)]
    #[test]
    fn counting_starts_with_the_first_command_of_the_process() {
        const ALONE: &str = "DOKIMASIA_UNIT_OWN_COUNTER";
        if std::env::var_os(ALONE).is_none() {
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runner::tests::counting_starts_with_the_first_command_of_the_process",
                ])
                .env(ALONE, "1")
                .output()
                .unwrap();
            let report = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success(), "{report}");
            // A name that matches nothing passes with no test run.
            assert!(report.contains("1 passed"), "{report}");
            return;
        }
        assert!(!counting_started());
        let spec = Spec {
            argv: ["cmd", "/c", "exit", "0"].map(OsString::from).to_vec(),
            cwd: std::env::temp_dir(),
            env: EnvPolicy {
                inherit: true,
                ..EnvPolicy::default()
            },
            timeout: None,
            output: Output::Discard,
        };
        let run = run(&spec, &Cancel::new());
        assert!(
            matches!(run.outcome, Outcome::Exited { code: 0 }),
            "{:?}",
            run.outcome
        );
        assert!(counting_started());
    }

    #[cfg(windows)]
    thread_local! {
        static WHILE_SUSPENDED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    #[cfg(windows)]
    fn run_while_suspended(_: u32) {
        if let Some(act) = WHILE_SUSPENDED.take() {
            act();
        }
    }

    /// `act` runs on this thread while the next child it spawns is still suspended.
    #[cfg(windows)]
    pub(crate) fn while_suspended(act: impl FnOnce() + 'static) {
        // The other tests of this process find nothing to run in the hook.
        confine::AFTER_SPAWN.get_or_init(|| run_while_suspended);
        WHILE_SUSPENDED.set(Some(Box::new(act)));
    }

    /// Everyone is denied deleting what is in the folder, later files included, until dropped.
    #[cfg(windows)]
    pub(crate) struct Undeletable(PathBuf);

    #[cfg(windows)]
    impl Undeletable {
        pub(crate) fn new(dir: &Path) -> Undeletable {
            icacls(dir, &["/deny", "*S-1-1-0:(OI)(CI)(DE,DC)"]);
            Undeletable(dir.to_path_buf())
        }
    }

    #[cfg(windows)]
    impl Drop for Undeletable {
        fn drop(&mut self) {
            icacls(&self.0, &["/remove:d", "*S-1-1-0"]);
        }
    }

    #[cfg(windows)]
    fn icacls(dir: &Path, args: &[&str]) {
        let done = Command::new("icacls").arg(dir).args(args).output().unwrap();
        assert!(done.status.success(), "icacls {args:?}: {done:?}");
    }

    #[test]
    fn a_log_already_gone_is_not_reported_as_left_behind() {
        let gone = std::env::temp_dir().join(format!("dokimasia-unit-{}-gone", std::process::id()));
        assert_eq!(remove_logs(&[&gone]), None);
    }

    #[cfg(windows)]
    #[test]
    fn logs_the_system_keeps_after_a_refused_resume_are_each_named() {
        let dir = std::env::temp_dir().join(format!("dokimasia-unit-{}-kept", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let (out, err) = (dir.join("out.log"), dir.join("err.log"));
        let spec = Spec {
            argv: ["cmd", "/c", "exit 0"].map(OsString::from).to_vec(),
            cwd: dir.clone(),
            env: EnvPolicy {
                inherit: true,
                ..EnvPolicy::default()
            },
            timeout: None,
            output: Output::Split {
                stdout: out.clone(),
                stderr: err.clone(),
            },
        };
        let _refused = Undeletable::new(&dir);
        let cancel = Cancel::new();
        let raised = cancel.clone();
        while_suspended(move || raised.cancel());

        let run = run(&spec, &cancel);

        assert_eq!((run.outcome, run.pid), (Outcome::Interrupted, None));
        let left = run.cleanup_error.expect("a refused removal");
        for log in [out, err] {
            let named = format!("{} is left behind: ", log.display());
            assert!(left.contains(&named), "{left}");
        }
    }

    /// Runs a command that writes a marker, `act` taking place while its child is suspended.
    #[cfg(windows)]
    fn stopped_while_suspended(
        name: &str,
        cancel: &Cancel,
        deadline: Option<Instant>,
        timeout: Option<Duration>,
        act: impl FnOnce() + 'static,
    ) {
        let marker = format!("dokimasia-unit-{}-{name}", std::process::id());
        let spec = Spec {
            argv: ["cmd", "/c", &format!("echo ran>{marker}")]
                .map(OsString::from)
                .to_vec(),
            cwd: std::env::temp_dir(),
            env: EnvPolicy {
                inherit: true,
                ..EnvPolicy::default()
            },
            timeout,
            output: Output::Log(std::env::temp_dir().join(format!("{marker}.log"))),
        };
        while_suspended(act);

        let run = run_until(&spec, cancel, deadline);

        assert!(WHILE_SUSPENDED.take().is_none(), "no child was spawned");
        let expected = if cancel.is_cancelled() {
            Outcome::Interrupted
        } else {
            Outcome::TimedOut
        };
        assert_eq!((run.outcome, run.pid), (expected, None));
        let log = std::env::temp_dir().join(format!("{marker}.log"));
        assert!(!log.exists(), "{} is left", log.display());
        assert!(!std::env::temp_dir().join(marker).exists(), "it ran");
    }

    #[cfg(windows)]
    #[test]
    fn a_deadline_passing_while_the_child_is_suspended_never_resumes_it() {
        let deadline = Instant::now() + Duration::from_secs(2);
        stopped_while_suspended("late", &Cancel::new(), Some(deadline), None, move || {
            while Instant::now() <= deadline {
                thread::sleep(POLL);
            }
        });
    }

    #[cfg(windows)]
    #[test]
    fn a_timeout_elapsing_while_the_child_is_suspended_never_resumes_it() {
        let timeout = Duration::from_secs(2);
        stopped_while_suspended("overdue", &Cancel::new(), None, Some(timeout), move || {
            thread::sleep(timeout)
        });
    }

    #[cfg(windows)]
    #[test]
    fn a_cancellation_while_the_child_is_suspended_never_resumes_it() {
        let cancel = Cancel::new();
        let raised = cancel.clone();
        stopped_while_suspended("cancelled", &cancel, None, None, move || raised.cancel());
    }

    #[test]
    fn empty_argv_is_a_spawn_failure() {
        let spec = Spec {
            argv: vec![],
            cwd: std::env::temp_dir(),
            env: EnvPolicy::default(),
            timeout: None,
            output: Output::Discard,
        };
        assert!(matches!(
            run(&spec, &Cancel::new()).outcome,
            Outcome::SpawnFailed { .. }
        ));
    }
}
