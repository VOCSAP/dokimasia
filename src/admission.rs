//! Which gates may run at once: one per repository whatever the state directory, and a
//! number of places per state directory.

use std::fmt;
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::contract::{self, ExitCode, Failure};
use crate::lock::{self, Lock};
use crate::runner::Cancel;
use crate::state;
use crate::temp;

const POLL: Duration = Duration::from_millis(200);

/// Counting the places takes milliseconds; longer than this, something is stuck.
const TRANSACTION_WAIT_S: u64 = 10;

const GATE: &str = "gate";

/// A place as `admission/gates/<run_id>.json` records it.
#[derive(Debug, Serialize, Deserialize)]
struct Holder {
    run_id: String,
    pid: u32,
    /// Pins the PID against reuse.
    process_created: Option<u64>,
    repository: String,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "run {} (pid {})", self.run_id, self.pid)
    }
}

/// One place, and its repository, until dropped.
pub struct Admission {
    entry: PathBuf,
    holder: Holder,
    /// Held until the place is recorded, so no other gate counts the places without it.
    transaction: Option<Lock>,
    /// Shared between gates; a build that takes it exclusively runs alone.
    _barrier: Lock,
    _repository: exclusive::RepositoryLock,
}

impl Admission {
    /// Records the place. Called once the run state exists, so that whoever is refused can
    /// ask for the status of the run it is told about.
    pub fn announce(&mut self) -> Result<(), Failure> {
        contract::write_json_atomic(&self.entry, &self.holder)
            .map_err(|e| environment(&self.entry, e))?;
        self.transaction = None;
        Ok(())
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        // Left behind, the entry is removed by the next gate, this process being gone.
        let _ = fs::remove_file(&self.entry);
    }
}

struct Candidate<'a> {
    home: &'a Path,
    common_dir: &'a Path,
    repository: String,
    run_id: &'a str,
    places: NonZeroU32,
}

enum Turn {
    Admitted(Box<Admission>),
    Refused(String),
}

/// Takes a place for the gate `run_id` of the repository whose shared git directory is
/// `common_dir`, retrying for up to `wait` seconds.
pub fn admit(
    home: &Path,
    common_dir: &Path,
    run_id: &str,
    places: NonZeroU32,
    wait: Option<u64>,
    cancel: &Cancel,
) -> Result<Box<Admission>, Failure> {
    let deadline = lock::deadline(wait)?;
    let candidate = Candidate {
        home,
        common_dir,
        repository: repository_key(common_dir)?,
        run_id,
        places,
    };
    loop {
        if cancel.is_cancelled() {
            return Err(Failure::new(
                ExitCode::Interrupted,
                "interrupted while waiting to start a gate",
            ));
        }
        match candidate.turn(cancel)? {
            Turn::Admitted(admission) => return Ok(admission),
            Turn::Refused(why) if Instant::now() >= deadline => {
                return Err(Failure::new(ExitCode::Busy, format!("gate busy {why}")));
            }
            Turn::Refused(_) => thread::sleep(POLL),
        }
    }
}

impl Candidate<'_> {
    /// One attempt: whatever it took is released when it is refused.
    fn turn(&self, cancel: &Cancel) -> Result<Turn, Failure> {
        let admission = self.home.join("admission");
        let gates = admission.join("gates");
        let repository = exclusive::RepositoryLock::try_take(self.common_dir, &self.repository)
            .map_err(|e| environment(self.common_dir, e))?;
        let Some(repository) = repository else {
            let holder = taken(&gates)?
                .into_iter()
                .find(|holder| holder.repository == self.repository);
            return Ok(Turn::Refused(match holder {
                Some(holder) => format!("[repository]: {holder} of this repository is running"),
                None => "[repository]: another gate of this repository is running".to_string(),
            }));
        };
        let Some(barrier) = lock::try_shared(self.home, GATE)? else {
            let owner = lock::owner(self.home, GATE).unwrap_or_else(|| "another gate".to_string());
            return Ok(Turn::Refused(format!(
                "[capacity]: {owner} holds {}",
                self.home.join("gate.lock").display()
            )));
        };
        let transaction = lock::acquire(
            &admission,
            GATE,
            "gate admission",
            Some(TRANSACTION_WAIT_S),
            cancel,
        )?;
        fs::create_dir_all(&gates).map_err(|e| environment(&gates, e))?;
        let live = taken(&gates)?;
        if live.len() >= self.places.get() as usize {
            let holders: Vec<String> = live.iter().map(Holder::to_string).collect();
            return Ok(Turn::Refused(format!(
                "[capacity]: {}/{} places taken by {}",
                live.len(),
                self.places,
                holders.join(", ")
            )));
        }
        let pid = std::process::id();
        Ok(Turn::Admitted(Box::new(Admission {
            entry: gates.join(format!("{}.json", self.run_id)),
            holder: Holder {
                run_id: self.run_id.to_string(),
                pid,
                process_created: state::process_created(pid),
                repository: self.repository.clone(),
            },
            transaction: Some(transaction),
            _barrier: barrier,
            _repository: repository,
        })))
    }
}

/// The places held under `gates`. The entry of a process that is gone is removed.
fn taken(gates: &Path) -> Result<Vec<Holder>, Failure> {
    let entries = match fs::read_dir(gates) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(environment(gates, e)),
    };
    let mut live = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| environment(gates, e))?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            // Its gate ended since the folder was listed.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(environment(&path, e)),
        };
        let holder: Holder = serde_json::from_slice(&bytes).map_err(|e| environment(&path, e))?;
        if state::process_alive(holder.pid, holder.process_created) {
            live.push(holder);
        } else if let Err(e) = fs::remove_file(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(environment(&path, e));
        }
    }
    Ok(live)
}

/// The same for every path naming one git directory, so for every worktree of a repository.
fn repository_key(common_dir: &Path) -> Result<String, Failure> {
    let id = temp::directory_id(common_dir).map_err(|e| environment(common_dir, e))?;
    let mut digest = Sha256::new();
    digest.update(id.volume.to_le_bytes());
    digest.update(id.index.to_le_bytes());
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn environment(path: &Path, error: impl fmt::Display) -> Failure {
    Failure::new(
        ExitCode::Environment,
        format!("{}: {error}", path.display()),
    )
}

#[cfg(windows)]
mod exclusive {
    use std::path::Path;
    use std::ptr::null;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    /// A named mutex, met by every gate of the machine whatever its state directory. It
    /// belongs to the thread that took it, where the raw handle keeps this value.
    pub struct RepositoryLock(HANDLE);

    impl RepositoryLock {
        /// `None` while another gate holds it.
        pub fn try_take(_common_dir: &Path, key: &str) -> Result<Option<Self>, String> {
            let name: Vec<u16> = format!("Global\\dokimasia-gate-repository-v1-{key}")
                .encode_utf16()
                .chain([0])
                .collect();
            // SAFETY: null attributes and a NUL-terminated name.
            let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
            if handle.is_null() {
                return Err(os_error("CreateMutexW"));
            }
            // SAFETY: the handle is open.
            let failure = match unsafe { WaitForSingleObject(handle, 0) } {
                // Abandoned is taken too. It is no sign of a crashed gate to rely on: the
                // mutex dies with its last handle, and a later gate then finds a new one.
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Ok(Some(RepositoryLock(handle))),
                WAIT_TIMEOUT => Ok(None),
                _ => Err(os_error("WaitForSingleObject")),
            };
            // SAFETY: the handle is open, not owned, and closed once.
            unsafe { CloseHandle(handle) };
            failure
        }
    }

    impl Drop for RepositoryLock {
        fn drop(&mut self) {
            // SAFETY: owned by this thread since `try_take`, and closed once.
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }

    fn os_error(call: &str) -> String {
        // SAFETY: reads the calling thread's last-error value.
        format!("{call} failed: os error {}", unsafe { GetLastError() })
    }
}

#[cfg(not(windows))]
mod exclusive {
    use std::fs::{File, TryLockError};
    use std::path::Path;

    /// An advisory lock on the shared git directory itself, opened for reading only.
    pub struct RepositoryLock {
        _directory: File,
    }

    impl RepositoryLock {
        /// `None` while another gate holds it.
        pub fn try_take(common_dir: &Path, _key: &str) -> Result<Option<Self>, String> {
            let directory = File::open(common_dir).map_err(|e| e.to_string())?;
            match directory.try_lock() {
                Ok(()) => Ok(Some(RepositoryLock {
                    _directory: directory,
                })),
                Err(TryLockError::WouldBlock) => Ok(None),
                Err(TryLockError::Error(e)) => Err(e.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_held_only_by_the_process_that_took_it() {
        let gates = std::env::temp_dir().join(format!("dokimasia-places-{}", std::process::id()));
        fs::create_dir_all(&gates).unwrap();
        let pid = std::process::id();
        let created = state::process_created(pid);
        for (run_id, process_created) in [
            ("alive", created),
            ("reused-pid", created.map(|stamp| stamp.wrapping_add(1))),
        ] {
            let holder = Holder {
                run_id: run_id.to_string(),
                pid,
                process_created,
                repository: String::new(),
            };
            contract::write_json_atomic(&gates.join(format!("{run_id}.json")), &holder).unwrap();
        }

        let held: Vec<String> = taken(&gates)
            .unwrap()
            .into_iter()
            .map(|holder| holder.run_id)
            .collect();

        assert_eq!(held, ["alive"]);
        assert!(!gates.join("reused-pid.json").exists());
        fs::remove_file(gates.join("alive.json")).unwrap();
        fs::remove_dir(&gates).unwrap();
    }
}
