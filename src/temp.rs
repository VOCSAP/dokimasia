use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::contract::{Cleanup, CleanupStatus, ExitCode, Failure};
use crate::runner::{self, Cancel, EnvPolicy, Outcome as RunOutcome, Output, Run, Spec};
use crate::state::{self, RunFiles, RunState};

/// External tool that owns disposable folders. `create` prints the new folder path on stdout;
/// `remove` receives the folder path as its last argument.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScratchProvider {
    pub create: Vec<OsString>,
    pub remove: Vec<OsString>,
    /// Folder the provider allocates under, made before each create. Its `{root}` placeholder
    /// is already replaced in `create` and `remove`.
    pub root: Option<PathBuf>,
    /// Folder the commands start in: a repo-scoped provider takes its scope from it. Used only
    /// while it is a directory, otherwise the commands start in the temp dir.
    pub cwd: Option<PathBuf>,
}

/// A disposable work directory. Removal goes through the provider only, never through a
/// recursive delete of our own: without a provider the folder is kept and reported `left`.
/// Every finalization records its `Cleanup` in the run state file. Dropping an unfinished
/// `WorkDir`, including during a panic, still attempts the removal and records it.
#[derive(Debug)]
pub struct WorkDir {
    path: PathBuf,
    origin: Origin,
    run: RunFiles,
    finished: bool,
}

/// A folder for a `WorkDir`, not yet used.
#[derive(Debug)]
pub struct Obtained {
    path: PathBuf,
    origin: Origin,
    /// Open on the folder obtained, `None` when it cannot be opened. While it is open the
    /// folder keeps its record, so no other folder can take its identifier.
    held: Option<fs::File>,
}

impl Obtained {
    fn new(path: PathBuf, origin: Origin) -> Obtained {
        let held = open_held(&path).ok();
        Obtained { path, origin, held }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The open folder, for whoever claims it: `self` does not keep it, so the folder stays
    /// open only as long as the returned value lives.
    pub fn hand_over(&mut self) -> Held {
        Held {
            file: self.held.take(),
            path: self.path.clone(),
        }
    }

    /// Records the folder as `left` and removes nothing: being handed a folder says nothing
    /// about whether another run is about to write in it.
    pub fn leave(self, run: &RunFiles, state: &mut RunState) -> Cleanup {
        let cleanup = Cleanup {
            work_dir: Some(display(&self.path)),
            status: CleanupStatus::Left,
            reason: Some("ownership not established".to_string()),
            operator_command: remove_command(&self.origin, &self.path),
        };
        state.work_dir = cleanup.work_dir.clone();
        state.cleanup = Some(cleanup.clone());
        let _ = state::write_state(run, state);
        cleanup
    }

    pub fn start(self, run: &RunFiles, state: &mut RunState) -> Result<WorkDir, Failure> {
        let work = WorkDir {
            path: self.path,
            origin: self.origin,
            run: run.clone(),
            finished: false,
        };
        state.work_dir = Some(display(&work.path));
        state::write_state(run, state).map_err(|e| {
            Failure::new(
                ExitCode::Environment,
                format!("cannot write the run state: {e}"),
            )
        })?;
        fs::create_dir_all(work.tmp_dir()).map_err(|e| {
            Failure::new(
                ExitCode::Environment,
                format!("cannot create {}: {e}", work.tmp_dir().display()),
            )
        })?;
        Ok(work)
    }
}

/// A folder obtained, still open.
pub struct Held {
    file: Option<fs::File>,
    path: PathBuf,
}

impl Held {
    /// Whether the path still names the folder that was obtained: the folder held open and
    /// the one opened now have the same identity and stand at the same place. Whatever
    /// cannot be opened or read is not the same.
    pub fn is_unchanged(&self) -> bool {
        let Some(held) = &self.file else {
            return false;
        };
        let Ok(named) = open_directory(&self.path) else {
            return false;
        };
        let (Ok(was), Ok(is)) = (handle_identity(held), path_side_identity(&named)) else {
            return false;
        };
        was.volume == is.volume && was.index == is.index && same_place(held, &named)
    }
}

#[derive(Debug)]
enum Origin {
    Provider(Box<Provider>),
    Fallback,
    /// Given by the caller: never removed.
    Caller,
}

/// A provider with the environment and time limit its commands run under.
#[derive(Debug, Clone)]
struct Provider {
    commands: ScratchProvider,
    env: EnvPolicy,
    timeout: Duration,
}

impl WorkDir {
    /// Provider commands run through the shared runner, each bounded by `timeout`, under the
    /// inherited environment minus the reserved keys: the project's `[env]` never reaches the
    /// machine's provider. The folder is set in `state.work_dir` and the state written before
    /// this returns. A folder under `refuse_under` is refused before anything is written in
    /// it: a provider folder there is left to its owner, neither used nor removed, and
    /// recorded in the state as a `left` cleanup with the provider's remove command. A provider
    /// folder that is a link or junction is refused too, but without a remove command, which
    /// could follow the link: the reason names the path and, when readable, its target.
    /// `cancel` stops the create command, not the removal of the folder it made.
    pub fn create(
        provider: Option<&ScratchProvider>,
        fallback_root: &Path,
        timeout: Duration,
        refuse_under: Option<&Path>,
        run: &RunFiles,
        state: &mut RunState,
        cancel: &Cancel,
    ) -> Result<WorkDir, Failure> {
        WorkDir::obtain(
            provider,
            fallback_root,
            timeout,
            refuse_under,
            run,
            state,
            cancel,
        )?
        .start(run, state)
    }

    /// `create` stopped before anything is written in the folder, for a caller that may
    /// have to leave it alone. Dropped unstarted, the folder is neither used nor removed.
    pub fn obtain(
        provider: Option<&ScratchProvider>,
        fallback_root: &Path,
        timeout: Duration,
        refuse_under: Option<&Path>,
        run: &RunFiles,
        state: &mut RunState,
        cancel: &Cancel,
    ) -> Result<Obtained, Failure> {
        match make(provider, fallback_root, timeout, refuse_under, cancel) {
            Ok((path, origin)) => Ok(Obtained::new(path, origin)),
            Err(refused) => {
                if let Some(left) = refused.left {
                    state.work_dir = left.work_dir.clone();
                    state.cleanup = Some(left);
                    let _ = state::write_state(run, state);
                }
                Err(refused.failure)
            }
        }
    }

    /// The folder `reserved_child(root, run_id)`, made where the gate has already published
    /// it as its own: no other gate adopts it or writes in it before it exists.
    pub fn obtain_reserved(
        root: &Path,
        run_id: &str,
        refuse_under: Option<&Path>,
    ) -> Result<Obtained, Failure> {
        refuse_inside(root, refuse_under)?;
        Ok(Obtained::new(
            create_child(root, &reserved_name(run_id))?,
            Origin::Fallback,
        ))
    }

    /// An existing directory given by the caller; every finalization reports it `kept`. Its
    /// `repo`, `tmp` or `logs`, when present, must not be a link or junction: the run would
    /// write through it. A non-empty `logs` is refused too, since its entries could stand at
    /// the predictable names of this run's logs.
    pub fn adopt(
        path: &Path,
        refuse_under: Option<&Path>,
        run: &RunFiles,
        state: &mut RunState,
    ) -> Result<WorkDir, Failure> {
        check_adoptable(path, refuse_under)?;
        Obtained::new(path.to_path_buf(), Origin::Caller).start(run, state)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.path.join("tmp")
    }

    /// TEMP, TMP and TMPDIR for children, so the files they create stay inside the work dir.
    pub fn child_env(&self) -> Vec<(OsString, OsString)> {
        let tmp = self.tmp_dir().into_os_string();
        ["TEMP", "TMP", "TMPDIR"]
            .into_iter()
            .map(|key| (OsString::from(key), tmp.clone()))
            .collect()
    }

    pub fn finish(mut self) -> Cleanup {
        self.finished = true;
        let cleanup = self.release();
        self.record(&cleanup);
        cleanup
    }

    /// Finalizes without removal: the folder stays, reported `kept`.
    pub fn keep(mut self) -> Cleanup {
        self.finished = true;
        let cleanup = self.kept();
        self.record(&cleanup);
        cleanup
    }

    fn kept(&self) -> Cleanup {
        Cleanup {
            work_dir: Some(display(&self.path)),
            status: CleanupStatus::Kept,
            reason: None,
            operator_command: remove_command(&self.origin, &self.path),
        }
    }

    /// Best effort: `finish` and `keep` also hand the result to their caller for the verdict.
    fn record(&self, cleanup: &Cleanup) {
        if let Ok(mut state) = state::read_state(&self.run) {
            state.cleanup = Some(cleanup.clone());
            let _ = state::write_state(&self.run, &state);
        }
    }

    fn release(&self) -> Cleanup {
        match &self.origin {
            Origin::Provider(provider) => provider_remove(provider, &self.path, &Cancel::new()),
            Origin::Fallback => left_without_provider(&self.path),
            Origin::Caller => self.kept(),
        }
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let cleanup = self.release();
            self.record(&cleanup);
        }
    }
}

/// A folder that was not used, with the `left` cleanup to report when it was created.
struct Refused {
    failure: Failure,
    left: Option<Cleanup>,
}

impl From<Failure> for Refused {
    fn from(failure: Failure) -> Self {
        Refused {
            failure,
            left: None,
        }
    }
}

fn provider_of(commands: &ScratchProvider, timeout: Duration) -> Provider {
    Provider {
        commands: commands.clone(),
        env: EnvPolicy {
            inherit: true,
            ..EnvPolicy::default()
        },
        timeout,
    }
}

fn make(
    provider: Option<&ScratchProvider>,
    fallback_root: &Path,
    timeout: Duration,
    refuse_under: Option<&Path>,
    cancel: &Cancel,
) -> Result<(PathBuf, Origin), Refused> {
    let Some(commands) = provider else {
        refuse_inside(fallback_root, refuse_under)?;
        return Ok((fallback_create(fallback_root)?, Origin::Fallback));
    };
    if let Some(root) = &commands.root {
        prepare_root(root, refuse_under)?;
    }
    let provider = provider_of(commands, timeout);
    let path = provider_create(&provider, cancel)?;
    let left = |reason: &str, operator_command| Cleanup {
        work_dir: Some(display(&path)),
        status: CleanupStatus::Left,
        reason: Some(reason.to_string()),
        operator_command,
    };
    if fs::symlink_metadata(&path).is_ok_and(|meta| is_link(&meta)) {
        let target = fs::read_link(&path)
            .map(|target| format!(" to {}", target.display()))
            .unwrap_or_default();
        let reason = format!(
            "{}: a link or junction{target}, refused: inspect it by hand",
            path.display()
        );
        // No remove command: a removal could follow the link.
        return Err(Refused {
            left: Some(left(&reason, None)),
            failure: Failure::new(
                ExitCode::Environment,
                format!("scratch provider create: {reason}"),
            ),
        });
    }
    if let Err(failure) = refuse_inside(&path, refuse_under) {
        let command = operator_command(&provider.commands.remove, &path);
        return Err(Refused {
            failure,
            left: Some(left("inside the source: refused, not used", Some(command))),
        });
    }
    Ok((path, Origin::Provider(Box::new(provider))))
}

/// Makes the provider root when it is missing. A root under the source is refused, and so is
/// any link or junction on its path, a parent included: the provider would allocate through
/// it. Nothing is created before every existing component has been checked.
fn prepare_root(root: &Path, refuse_under: Option<&Path>) -> Result<(), Failure> {
    refuse_inside(root, refuse_under)?;
    let mut components: Vec<&Path> = root.ancestors().collect();
    components.reverse();
    for component in components {
        match fs::symlink_metadata(component) {
            Ok(meta) if is_link(&meta) => {
                return Err(Failure::new(
                    ExitCode::Usage,
                    format!(
                        "scratch root {}: {} is a link or junction, refused",
                        root.display(),
                        component.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    fs::create_dir_all(root).map_err(|e| {
        Failure::new(
            ExitCode::Environment,
            format!("cannot create the scratch root {}: {e}", root.display()),
        )
    })
}

/// A folder that outlives the run, created like a work directory and released by `remove`.
pub fn create_persistent(
    provider: Option<&ScratchProvider>,
    fallback_root: &Path,
    timeout: Duration,
    refuse_under: Option<&Path>,
    cancel: &Cancel,
) -> Result<PathBuf, Failure> {
    make(provider, fallback_root, timeout, refuse_under, cancel)
        .map(|(path, _)| path)
        .map_err(|refused| {
            let mut failure = refused.failure;
            if let Some(command) = refused.left.and_then(|left| left.operator_command) {
                failure.reason = format!("{}; remove by hand: {command}", failure.reason);
            }
            failure
        })
}

/// Removes a folder through the provider; without one it is left where it is.
pub fn remove(
    provider: Option<&ScratchProvider>,
    path: &Path,
    timeout: Duration,
    cancel: &Cancel,
) -> Cleanup {
    match provider {
        Some(commands) => provider_remove(&provider_of(commands, timeout), path, cancel),
        None => left_without_provider(path),
    }
}

fn left_without_provider(path: &Path) -> Cleanup {
    Cleanup {
        work_dir: Some(display(path)),
        status: CleanupStatus::Left,
        reason: Some("no scratch provider configured: the work directory is kept".to_string()),
        operator_command: None,
    }
}

/// Every refusal of `WorkDir::adopt`, writing nothing, so a caller can check a directory
/// before it takes a lock or creates a run.
pub fn check_adoptable(path: &Path, refuse_under: Option<&Path>) -> Result<(), Failure> {
    if !path.is_dir() {
        return Err(Failure::new(
            ExitCode::Usage,
            format!("{}: not a directory", path.display()),
        ));
    }
    refuse_inside(path, refuse_under)?;
    for name in ["repo", "tmp", "logs"] {
        let entry = path.join(name);
        if fs::symlink_metadata(&entry).is_ok_and(|meta| is_link(&meta)) {
            return Err(Failure::new(
                ExitCode::Usage,
                format!("{}: a link or junction, refused", entry.display()),
            ));
        }
    }
    let logs = path.join("logs");
    if fs::read_dir(&logs).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(Failure::new(
            ExitCode::Usage,
            format!("{}: not empty, refused", logs.display()),
        ));
    }
    Ok(())
}

/// Any reparse point on Windows (symbolic link, junction, mount point), a symbolic link elsewhere.
pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Which file a path names, and how many names that file has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    pub(crate) volume: u64,
    pub(crate) index: u128,
    pub(crate) names: u64,
}

/// How many names the file at `path` has: more than one means hard links.
pub(crate) fn link_count(path: &Path) -> io::Result<u64> {
    file_id(path).map(|file| file.names)
}

pub(crate) fn file_id(path: &Path) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        handle_id(&fs::File::open(path)?)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).map(|meta| FileId {
            volume: meta.dev(),
            index: meta.ino().into(),
            names: meta.nlink(),
        })
    }
}

/// `file_id` of the directory `path` leads to, links followed.
pub(crate) fn directory_id(path: &Path) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        handle_id(&open_directory(path)?)
    }
    #[cfg(not(windows))]
    {
        file_id(&fs::canonicalize(path)?)
    }
}

/// The directory `path` leads to, links followed, opened for nothing but to identify it.
fn open_directory(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        // Without backup semantics Windows refuses to open a directory. No access right
        // is needed to identify it.
        fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        fs::File::open(path)
    }
}

/// `open_directory` that nobody can move or remove the folder under: where that is not
/// possible the open file still keeps the folder's identifier from being reused.
fn open_held(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        // A handle opened for no access takes no part in sharing checks, so one is asked.
        fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        open_directory(path)
    }
}

fn handle_identity(file: &fs::File) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        handle_id(file)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        file.metadata().map(|meta| FileId {
            volume: meta.dev(),
            index: meta.ino().into(),
            names: meta.nlink(),
        })
    }
}

#[cfg(test)]
thread_local! {
    /// What the next `Obtained::is_unchanged` reads as the identity of the path, in place of
    /// the real one: a file system that gives a replaced folder the identifier of the old.
    static PATH_IDENTITY: std::cell::Cell<Option<FileId>> = const { std::cell::Cell::new(None) };
}

fn path_side_identity(named: &fs::File) -> io::Result<FileId> {
    #[cfg(test)]
    if let Some(forced) = PATH_IDENTITY.with(std::cell::Cell::get) {
        return Ok(forced);
    }
    handle_identity(named)
}

/// Whether two open folders stand at the same place. Where the system cannot tell, the
/// identity decides alone.
fn same_place(a: &fs::File, b: &fs::File) -> bool {
    #[cfg(windows)]
    {
        matches!((final_path(a), final_path(b)), (Ok(a), Ok(b)) if a == b)
    }
    #[cfg(not(windows))]
    {
        let _ = (a, b);
        true
    }
}

#[cfg(windows)]
fn final_path(file: &fs::File) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut buffer = vec![0u16; 512];
    loop {
        // SAFETY: the handle is open for the call and `buffer` has room for its length.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buffer.len() {
            return Ok(String::from_utf16_lossy(&buffer[..len]).to_lowercase());
        }
        buffer.resize(len + 1, 0);
    }
}

#[cfg(windows)]
fn handle_id(file: &fs::File) -> io::Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the call and `info` is a valid place to write.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // The 64-bit index of `info` is not unique on ReFS, whose identifiers have 128 bits.
    let mut id = FILE_ID_INFO::default();
    // SAFETY: the handle is open for the call and `id` has room for the size given.
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileId {
        volume: id.VolumeSerialNumber,
        index: u128::from_le_bytes(id.FileId.Identifier),
        names: info.nNumberOfLinks.into(),
    })
}

/// `path` with links followed as far as it exists, the missing rest appended unchanged.
pub fn resolved(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(existing) {
            return rest
                .iter()
                .rev()
                .fold(canonical, |acc, part| acc.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Where an atomic write to `path` lands: its directory with links followed, its file name as
/// given. The write renames over a link standing at `path` instead of following it, so that
/// link must not decide where the file ends up.
pub fn resolved_write_target(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolved(parent).join(name),
        _ => resolved(path),
    }
}

fn refuse_inside(path: &Path, root: Option<&Path>) -> Result<(), Failure> {
    let Some(root) = root else {
        return Ok(());
    };
    if state::inside_source(path, root) {
        return Err(Failure::new(
            ExitCode::Usage,
            format!(
                "{}: a work directory inside the source {} is refused",
                path.display(),
                root.display()
            ),
        ));
    }
    Ok(())
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Provider output is a path or an error line; anything longer is truncated.
const PROVIDER_OUTPUT_LIMIT: usize = 64 * 1024;

/// Runs a provider command; `Err` carries why it did not exit 0, and what it had printed.
fn invoke(
    provider: &Provider,
    argv: &[OsString],
    extra: Option<&Path>,
    cancel: &Cancel,
) -> Result<Run, (String, Vec<u8>)> {
    if cancel.is_cancelled() {
        return Err(("interrupted".to_string(), Vec::new()));
    }
    let mut argv = argv.to_vec();
    argv.extend(extra.map(|path| path.as_os_str().to_os_string()));
    // Resolved from the temp dir and made absolute before the cwd changes: a program of the
    // tested repository must not be found through that cwd.
    let temp = std::env::temp_dir();
    let Some(program) = argv.first() else {
        return Err(("empty argv".to_string(), Vec::new()));
    };
    let Some(program) = runner::resolve_in_env(program, &temp, &provider.env) else {
        let reason = format!("program not found: {}", argv[0].to_string_lossy());
        return Err((reason, Vec::new()));
    };
    let project = provider.commands.cwd.as_deref().filter(|dir| dir.is_dir());
    if let Some(project) = project
        && state::inside_source(&program, project)
    {
        let reason = format!(
            "program {} is inside the project {}: refused, not launched",
            program.display(),
            project.display()
        );
        return Err((reason, Vec::new()));
    }
    argv[0] = program.into_os_string();
    let cwd = project.map_or(temp, Path::to_path_buf);
    let spec = Spec {
        argv,
        cwd,
        env: provider.env.clone(),
        timeout: Some(provider.timeout),
        output: Output::Capture {
            limit: PROVIDER_OUTPUT_LIMIT,
        },
    };
    let run = runner::run(&spec, cancel);
    let reason = match &run.outcome {
        RunOutcome::Exited { code: 0 } => return Ok(run),
        RunOutcome::Exited { code } => format!("exit {code}: {}", first_line(&run.stderr)),
        RunOutcome::TimedOut => format!("timed out after {:?}", provider.timeout),
        RunOutcome::Interrupted => "interrupted".to_string(),
        RunOutcome::SpawnFailed { reason } => reason.clone(),
    };
    Err((reason, run.stdout))
}

fn provider_create(provider: &Provider, cancel: &Cancel) -> Result<PathBuf, Refused> {
    let refused = |reason: String| {
        Failure::new(
            ExitCode::Environment,
            format!("scratch provider create: {reason}"),
        )
    };
    let run = match invoke(provider, &provider.commands.create, None, cancel) {
        Ok(run) => run,
        Err((_, printed)) if cancel.is_cancelled() => {
            return Err(interrupted_create(provider, &printed));
        }
        Err((reason, _)) => return Err(refused(reason).into()),
    };
    let path = PathBuf::from(first_line(&run.stdout));
    if !path.is_dir() {
        return Err(refused(format!(
            "printed {:?}, which is not a directory",
            path.display()
        ))
        .into());
    }
    Ok(path)
}

/// A create command stopped before it ended may have made its folder already: it is reported,
/// since nothing else records its path.
fn interrupted_create(provider: &Provider, printed: &[u8]) -> Refused {
    // An unfinished line may be a prefix of the path, naming another existing folder.
    let complete = printed
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(&[][..], |end| &printed[..=end]);
    let path = PathBuf::from(first_line(complete));
    let mut reason = "scratch provider create: interrupted".to_string();
    let left = path.is_dir().then(|| {
        reason = format!("{reason}, folder left at {}", path.display());
        // No remove command for a link: a removal could follow it.
        let link = fs::symlink_metadata(&path).is_ok_and(|meta| is_link(&meta));
        Cleanup {
            work_dir: Some(display(&path)),
            status: CleanupStatus::Left,
            reason: Some(reason.clone()),
            operator_command: (!link).then(|| operator_command(&provider.commands.remove, &path)),
        }
    });
    Refused {
        failure: Failure::new(ExitCode::Interrupted, reason),
        left,
    }
}

fn provider_remove(provider: &Provider, path: &Path, cancel: &Cancel) -> Cleanup {
    let left = |reason: String| Cleanup {
        work_dir: Some(display(path)),
        status: CleanupStatus::Left,
        reason: Some(reason),
        operator_command: Some(operator_command(&provider.commands.remove, path)),
    };
    match invoke(provider, &provider.commands.remove, Some(path), cancel) {
        Err((reason, _)) => left(format!("scratch provider remove: {reason}")),
        Ok(_) if path.exists() => {
            left("scratch provider remove: the directory is still there".to_string())
        }
        Ok(_) => Cleanup {
            work_dir: Some(display(path)),
            status: CleanupStatus::Removed,
            reason: None,
            operator_command: None,
        },
    }
}

/// What the operator runs to remove a folder that was left, when a provider made it.
fn remove_command(origin: &Origin, path: &Path) -> Option<String> {
    match origin {
        Origin::Provider(provider) => Some(operator_command(&provider.commands.remove, path)),
        Origin::Fallback | Origin::Caller => None,
    }
}

fn operator_command(remove: &[OsString], path: &Path) -> String {
    remove
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .chain(std::iter::once(display(path)))
        .map(|arg| {
            if arg.contains(' ') {
                format!("\"{arg}\"")
            } else {
                arg
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where the gate `run_id` creates its work directory when no provider gives one.
pub fn reserved_child(root: &Path, run_id: &str) -> PathBuf {
    root.join(reserved_name(run_id))
}

fn reserved_name(run_id: &str) -> String {
    format!("work-{run_id}")
}

fn fallback_create(root: &Path) -> Result<PathBuf, Failure> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    create_child(root, &format!("work-{}-{nanos:x}", std::process::id()))
}

fn create_child(root: &Path, name: &str) -> Result<PathBuf, Failure> {
    let failed = |e: std::io::Error| {
        Failure::new(
            ExitCode::Environment,
            format!(
                "cannot create a work directory under {}: {e}",
                root.display()
            ),
        )
    };
    fs::create_dir_all(root).map_err(failed)?;
    let path = root.join(name);
    fs::create_dir(&path).map_err(failed)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_id_is_the_same_for_one_file_and_differs_between_two() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("dokimasia-id-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let (first, second) = (root.join("first"), root.join("second"));
        fs::write(&first, "bytes").unwrap();
        fs::write(&second, "bytes").unwrap();
        let id = file_id(&first).unwrap();
        assert_eq!(file_id(&first).unwrap(), id);
        assert_ne!(file_id(&second).unwrap(), id);
    }

    /// A folder under the temp dir for one test, which leaves it there.
    fn obtained_in(name: &str) -> (PathBuf, Obtained) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "dokimasia-obtained-{}-{nanos}-{name}",
            std::process::id()
        ));
        let found = WorkDir::obtain_reserved(&root, "handed", None).unwrap();
        (root, found)
    }

    #[test]
    fn an_untouched_folder_is_the_one_obtained() {
        let (_, mut found) = obtained_in("untouched");
        assert!(found.hand_over().is_unchanged());
    }

    #[test]
    fn a_folder_that_was_never_opened_is_not_the_one_obtained() {
        let (_, mut found) = obtained_in("unopened");
        found.held = None;
        assert!(!found.hand_over().is_unchanged());
    }

    /// The system gives the replacement the identifier of the folder obtained: the folder
    /// held open tells them apart by the place it stands at.
    #[cfg(windows)]
    #[test]
    fn a_folder_replaced_by_one_with_the_same_identifier_is_not_the_one_obtained() {
        let (root, mut found) = obtained_in("reused");
        let first = directory_id(found.path()).unwrap();
        // Opened so that the folder can be moved, which the handle of a gate does not allow.
        drop(found.hand_over());
        let held = Held {
            file: open_directory(found.path()).ok(),
            path: found.path().to_path_buf(),
        };
        fs::rename(found.path(), root.join("moved")).unwrap();
        fs::create_dir(found.path()).unwrap();
        assert!(!held.is_unchanged());

        PATH_IDENTITY.with(|forced| forced.set(Some(first)));
        let unchanged = held.is_unchanged();
        PATH_IDENTITY.with(|forced| forced.set(None));

        assert!(!unchanged);
    }

    #[test]
    fn an_interrupted_create_ignores_a_path_it_did_not_finish_printing() {
        let commands = ScratchProvider {
            create: vec![OsString::from("scratch")],
            remove: vec![OsString::from("scratch")],
            ..ScratchProvider::default()
        };
        let provider = provider_of(&commands, Duration::from_secs(1));
        let existing = display(&std::env::temp_dir());
        assert!(
            interrupted_create(&provider, existing.as_bytes())
                .left
                .is_none()
        );
        let finished = format!("{existing}\n");
        assert!(
            interrupted_create(&provider, finished.as_bytes())
                .left
                .is_some()
        );
    }

    #[test]
    fn operator_command_appends_the_quoted_path() {
        let remove = vec![OsString::from("scratch"), OsString::from("rm")];
        assert_eq!(
            operator_command(&remove, Path::new("/path/to/work dir")),
            "scratch rm \"/path/to/work dir\""
        );
    }

    #[test]
    fn first_line_skips_blank_lines() {
        assert_eq!(first_line(b"\n  \nrefused: busy\nmore"), "refused: busy");
    }

    fn folder(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dokimasia-temp-{}-{nanos}-{name}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn provider_through(project: &Path, path: &Path) -> Provider {
        let pathext = ".COM;.EXE;.BAT;.CMD";
        Provider {
            commands: ScratchProvider {
                cwd: Some(project.to_path_buf()),
                ..ScratchProvider::default()
            },
            env: EnvPolicy {
                set: vec![
                    ("PATH".into(), path.as_os_str().to_os_string()),
                    ("PATHEXT".into(), pathext.into()),
                ],
                ..EnvPolicy::default()
            },
            timeout: Duration::from_secs(5),
        }
    }

    fn project_programs() -> Vec<(String, String)> {
        let mut programs = vec![(
            format!("planted-exe{}", std::env::consts::EXE_SUFFIX),
            "planted-exe".to_string(),
        )];
        if cfg!(windows) {
            for kind in ["cmd", "bat"] {
                programs.push((format!("planted-{kind}.{kind}"), format!("planted-{kind}")));
            }
        }
        programs
    }

    fn plant(dir: &Path) {
        for (file, _) in project_programs() {
            let script = "@echo off\r\necho ran> \"%~dp0ran.marker\"\r\n";
            fs::write(dir.join(file), script).unwrap();
        }
    }

    fn refusal(provider: &Provider, program: &OsString) -> String {
        invoke(
            provider,
            std::slice::from_ref(program),
            None,
            &Cancel::new(),
        )
        .unwrap_err()
        .0
    }

    #[test]
    fn a_program_found_through_an_absolute_path_entry_inside_the_project_is_refused() {
        let project = folder("project-path");
        let tools = project.join("node_modules").join(".bin");
        fs::create_dir_all(&tools).unwrap();
        plant(&tools);
        let provider = provider_through(&project, &tools);
        for (_, bare) in project_programs() {
            let reason = refusal(&provider, &OsString::from(&bare));
            assert!(reason.contains("inside the project"), "{bare}: {reason}");
            assert!(reason.contains("not launched"), "{bare}: {reason}");
        }
        assert!(!tools.join("ran.marker").exists());
    }

    #[test]
    fn an_absolute_program_path_inside_the_project_is_refused() {
        let project = folder("project-absolute");
        plant(&project);
        let provider = provider_through(&project, &folder("project-absolute-empty"));
        for (file, _) in project_programs() {
            let reason = refusal(&provider, &project.join(&file).into_os_string());
            assert!(reason.contains("inside the project"), "{file}: {reason}");
        }
        assert!(!project.join("ran.marker").exists());
    }

    fn link_dir(link: &Path, target: &Path) {
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(made.status.success(), "mklink {}", link.display());
        }
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn a_program_reached_through_a_link_into_the_project_is_refused() {
        let project = folder("project-linked");
        plant(&project);
        let link = folder("project-linked-outside").join("tools");
        link_dir(&link, &project);
        let provider = provider_through(&project, &link);
        for (_, bare) in project_programs() {
            let reason = refusal(&provider, &OsString::from(&bare));
            assert!(reason.contains("inside the project"), "{bare}: {reason}");
        }
        assert!(!project.join("ran.marker").exists());
    }

    #[test]
    fn a_program_outside_the_project_is_not_refused() {
        let project = folder("project-outside");
        let tools = folder("project-outside-tools");
        plant(&tools);
        let provider = provider_through(&project, &tools);
        for (_, bare) in project_programs() {
            let ran = invoke(&provider, &[OsString::from(&bare)], None, &Cancel::new());
            if let Err((reason, _)) = ran {
                assert!(!reason.contains("inside the project"), "{bare}: {reason}");
            }
        }
    }
}
