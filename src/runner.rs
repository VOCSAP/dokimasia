use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::contract::ExitCode;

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

impl EnvPolicy {
    /// The child environment built from `parent`: inherited minus purged keys, then `set`.
    pub fn resolve(
        &self,
        parent: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = if self.inherit {
            parent
                .into_iter()
                .filter(|(key, _)| !self.purged(key))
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
    /// Combined stdout and stderr, truncated at `LOG_LIMIT`; `None` discards the output.
    pub log: Option<PathBuf>,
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
}

/// Shared cancellation flag; cancelling kills the whole process tree of a running step.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Cancel::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Resolves `name` over PATH x PATHEXT. Windows `Command` only appends `.exe`, so a bare
/// `npm` (an extensionless shell script next to `npm.cmd`) would otherwise not be found.
pub fn resolve_program(
    name: &OsStr,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.is_absolute() || candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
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
    for dir in std::env::split_paths(path?) {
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

fn is_batch(program: &Path) -> bool {
    program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

struct LogSink {
    file: File,
    written: u64,
    truncated: bool,
}

impl LogSink {
    fn push(&mut self, bytes: &[u8]) {
        let room = LOG_LIMIT.saturating_sub(self.written) as usize;
        let kept = bytes.len().min(room);
        if kept > 0 && self.file.write_all(&bytes[..kept]).is_ok() {
            self.written += kept as u64;
        }
        if kept < bytes.len() {
            self.truncated = true;
        }
    }
}

fn pump(mut source: impl Read + Send + 'static, sink: Arc<Mutex<LogSink>>) -> JoinHandle<()> {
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
pub fn run(spec: &Spec, cancel: &Cancel) -> Run {
    let started = Instant::now();
    let failed = |reason: String| Run {
        outcome: Outcome::SpawnFailed { reason },
        duration: started.elapsed(),
        log_truncated: false,
        pid: None,
    };
    let Some((program, args)) = spec.argv.split_first() else {
        return failed("empty argv".to_string());
    };
    let env = spec.env.resolve(std::env::vars_os());
    let Some(resolved) = resolve_program(program, lookup(&env, "PATH"), lookup(&env, "PATHEXT"))
    else {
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
    let sink = match &spec.log {
        Some(path) => match File::create(path) {
            Ok(file) => Some(Arc::new(Mutex::new(LogSink {
                file,
                written: 0,
                truncated: false,
            }))),
            Err(e) => return failed(format!("cannot create log {}: {e}", path.display())),
        },
        None => None,
    };
    if sink.is_some() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }

    let mut confined = match confine::spawn(&mut command) {
        Ok(confined) => confined,
        Err(reason) => return failed(reason),
    };
    let pid = confined.child.id();
    let mut readers = Vec::new();
    if let Some(sink) = &sink {
        if let Some(out) = confined.child.stdout.take() {
            readers.push(pump(out, Arc::clone(sink)));
        }
        if let Some(err) = confined.child.stderr.take() {
            readers.push(pump(err, Arc::clone(sink)));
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
        if spec.timeout.is_some_and(|limit| started.elapsed() >= limit) {
            confined.terminate();
            break Outcome::TimedOut;
        }
        thread::sleep(POLL);
    };
    let _ = confined.child.wait();
    confined.close();
    for reader in readers {
        let _ = reader.join();
    }
    let log_truncated =
        sink.is_some_and(|sink| sink.lock().unwrap_or_else(|e| e.into_inner()).truncated);
    Run {
        outcome,
        duration: started.elapsed(),
        log_truncated,
        pid: Some(pid),
    }
}

#[cfg(windows)]
mod confine {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use std::ptr::null;

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    struct OwnedHandle(HANDLE);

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
    fn create_job() -> Result<OwnedHandle, String> {
        // SAFETY: null name and attributes.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(os_error("CreateJobObjectW"));
        }
        let job = OwnedHandle(job);
        // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a valid value with no limit set.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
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

    /// The child is created suspended and joins the job before its first instruction, so
    /// nothing it starts can escape. Stable `Command` exposes no job attribute list, and
    /// building the command line by hand would lose its batch-file argument escaping.
    pub fn spawn(command: &mut Command) -> Result<Confined, String> {
        let job = create_job()?;
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        // SAFETY: both handles are valid; the child handle is owned by `child`.
        let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
        let started = if assigned == 0 {
            Err(os_error("AssignProcessToJobObject"))
        } else {
            resume(child.id())
        };
        if let Err(reason) = started {
            let _ = child.kill();
            let _ = child.wait();
            return Err(reason);
        }
        Ok(Confined {
            child,
            job: Some(job),
        })
    }
}

#[cfg(not(windows))]
mod confine {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    pub struct Confined {
        pub child: Child,
        group_open: bool,
    }

    impl Confined {
        pub fn terminate(&self) {
            self.kill_group();
        }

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
    pub fn spawn(command: &mut Command) -> Result<Confined, String> {
        command.process_group(0);
        let child = command.spawn().map_err(|e| format!("spawn failed: {e}"))?;
        Ok(Confined {
            child,
            group_open: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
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

    #[test]
    fn empty_argv_is_a_spawn_failure() {
        let spec = Spec {
            argv: vec![],
            cwd: std::env::temp_dir(),
            env: EnvPolicy::default(),
            timeout: None,
            log: None,
        };
        assert!(matches!(
            run(&spec, &Cancel::new()).outcome,
            Outcome::SpawnFailed { .. }
        ));
    }
}
