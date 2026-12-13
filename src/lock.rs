//! Single-holder lock on a flat file, with the holder named in a file beside it.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::contract::{self, ExitCode, Failure};
use crate::runner::Cancel;

const LOCK_POLL: Duration = Duration::from_millis(200);

/// Held for the whole run; the OS releases the file lock when the process ends, even killed.
pub struct Lock {
    _file: File,
    /// Owner of the lock, beside it: Windows refuses reads of a file locked by another process.
    owner_path: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct LockOwner {
    run_id: String,
    pid: u32,
}

/// Win32 share flags: without `FILE_SHARE_DELETE` the held lock file cannot be renamed or
/// deleted, so a second run always meets the same file.
#[cfg(windows)]
const LOCK_SHARE_MODE: u32 = 0x1 | 0x2;

/// Takes `<dir>/<name>.lock`, waiting up to `wait` seconds; `label` names the lock in refusals.
pub fn acquire(
    dir: &Path,
    name: &str,
    label: &str,
    wait: Option<u64>,
    cancel: &Cancel,
) -> Result<Lock, Failure> {
    let env = |what: &Path, e: std::io::Error| {
        Failure::new(ExitCode::Environment, format!("{}: {e}", what.display()))
    };
    let interrupted = || {
        Failure::new(
            ExitCode::Interrupted,
            format!("interrupted while waiting for the {label} lock"),
        )
    };
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(wait.unwrap_or(0)))
        .ok_or_else(|| {
            Failure::new(
                ExitCode::Usage,
                format!("--wait {}: too large", wait.unwrap_or(0)),
            )
        })?;
    fs::create_dir_all(dir).map_err(|e| env(dir, e))?;
    let path = dir.join(format!("{name}.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, LOCK_SHARE_MODE);
    let file = options.open(&path).map_err(|e| env(&path, e))?;
    let owner_path = dir.join(format!("{name}.lock.json"));
    loop {
        if cancel.is_cancelled() {
            return Err(interrupted());
        }
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(LOCK_POLL);
                if cancel.is_cancelled() {
                    return Err(interrupted());
                }
            }
            Err(TryLockError::WouldBlock) => {
                let owner = fs::read(&owner_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<LockOwner>(&bytes).ok())
                    .map(|o| format!("run {} (pid {})", o.run_id, o.pid))
                    .unwrap_or_else(|| format!("another {label}"));
                return Err(Failure::new(
                    ExitCode::Busy,
                    format!("{label} busy: {owner} holds {}", path.display()),
                ));
            }
            Err(TryLockError::Error(e)) => return Err(env(&path, e)),
        }
    }
    // The previous holder's owner file would name it to a waiter until ours replaces it.
    match fs::remove_file(&owner_path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(env(&owner_path, e)),
        _ => {}
    }
    Ok(Lock {
        _file: file,
        owner_path,
    })
}

impl Lock {
    /// Names the holder beside the lock; called once the run state exists, so a reader of the
    /// owner file can always ask for that run's status.
    pub fn announce(&self, run_id: &str) -> Result<(), Failure> {
        let owner = LockOwner {
            run_id: run_id.to_string(),
            pid: std::process::id(),
        };
        contract::write_json_atomic(&self.owner_path, &owner).map_err(|e| {
            Failure::new(
                ExitCode::Environment,
                format!("{}: {e}", self.owner_path.display()),
            )
        })
    }
}
