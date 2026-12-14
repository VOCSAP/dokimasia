//! Probe for the two exclusions between gates: a repository-wide named mutex, and the
//! `gate.lock` of a state home. Driven by the `repo_lock` integration test. Not shipped.

#[cfg(windows)]
fn main() {
    windows::main()
}

#[cfg(not(windows))]
fn main() {
    panic!("these probes measure Windows primitives only");
}

#[cfg(windows)]
mod windows {
    use std::env;
    use std::ffi::OsStr;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use sha2::{Digest, Sha256};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo,
        GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    /// `git rev-parse --git-common-dir`, then the identity of the directory it names, so that
    /// every alias of one repository yields one key.
    fn repository_key(dir: &Path) -> (PathBuf, String) {
        let mut git = Command::new("git");
        git.arg("-C")
            .arg(dir)
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        for (name, _) in env::vars_os() {
            if name.to_string_lossy().to_uppercase().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        let out = git.output().expect("git");
        assert!(
            out.status.success(),
            "git: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());

        // A directory handle needs backup semantics; no access right is needed to identify it.
        let handle = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&common)
            .expect("open the common dir");
        let mut id = FILE_ID_INFO::default();
        // SAFETY: the handle is open for the call and `id` has room for the size given.
        let read = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        assert_ne!(read, 0, "GetFileInformationByHandleEx");
        let mut digest = Sha256::new();
        digest.update(id.VolumeSerialNumber.to_le_bytes());
        digest.update(id.FileId.Identifier);
        let key = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (common, key)
    }

    struct Mutex(HANDLE);

    impl Mutex {
        /// Opens or creates the mutex of the repository of `dir`, without owning it.
        fn open(dir: &Path) -> Mutex {
            let name = format!(
                "Global\\dokimasia-gate-repository-v1-{}",
                repository_key(dir).1
            );
            let wide: Vec<u16> = OsStr::new(&name).encode_wide().chain([0]).collect();
            // SAFETY: null attributes and a NUL-terminated name.
            let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
            // SAFETY: reads the calling thread's last-error value.
            assert!(
                !handle.is_null(),
                "CreateMutexW {name}: os error {}",
                unsafe { GetLastError() }
            );
            println!("name {name}");
            Mutex(handle)
        }

        /// Takes the mutex without waiting.
        fn try_take(&self) -> &'static str {
            // SAFETY: the handle is open.
            match unsafe { WaitForSingleObject(self.0, 0) } {
                WAIT_OBJECT_0 => "taken",
                WAIT_ABANDONED => "abandoned",
                WAIT_TIMEOUT => "busy",
                other => panic!("WaitForSingleObject returned {other}"),
            }
        }

        fn release(&self) -> bool {
            // SAFETY: the handle is open; releasing without owning only fails.
            unsafe { ReleaseMutex(self.0) != 0 }
        }
    }

    impl Drop for Mutex {
        fn drop(&mut self) {
            // SAFETY: opened by `open` and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Opens `<home>/gate.lock` as the gate does, or with the delete sharing std adds.
    fn lock_file(home: &Path, share_delete: bool) -> File {
        fs::create_dir_all(home).expect("home");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        if !share_delete {
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        options.open(home.join("gate.lock")).expect("gate.lock")
    }

    fn try_lock(file: &File, mode: &str) -> &'static str {
        let taken = match mode {
            "shared" => file.try_lock_shared(),
            "exclusive" => file.try_lock(),
            other => panic!("unknown lock mode {other}"),
        };
        match taken {
            Ok(()) => "taken",
            Err(fs::TryLockError::WouldBlock) => "busy",
            Err(fs::TryLockError::Error(e)) => panic!("try_lock: {e}"),
        }
    }

    /// Raises `ready`, then holds until `release` appears.
    fn hold_until(ready: &Path, release: &Path) {
        std::io::stdout().flush().expect("stdout");
        fs::write(ready, "").expect("ready flag");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !release.exists() {
            assert!(Instant::now() < deadline, "no {}", release.display());
            sleep(Duration::from_millis(10));
        }
    }

    pub fn main() {
        let args: Vec<String> = env::args().skip(1).collect();
        let path = Path::new(&args[1]);
        match args[0].as_str() {
            "key" => {
                let (common, key) = repository_key(path);
                println!("common {}", common.display());
                println!("key {key}");
                match File::open(&common) {
                    Ok(_) => println!("std-open ok"),
                    Err(e) => println!("std-open {e}"),
                }
            }
            "mutex-hold" => {
                let mutex = Mutex::open(path);
                println!("{}", mutex.try_take());
                hold_until(Path::new(&args[2]), Path::new(&args[3]));
                assert!(mutex.release(), "release");
            }
            "mutex-try" => {
                let mutex = Mutex::open(path);
                println!("{}", mutex.try_take());
                // Not owning it, this only fails.
                mutex.release();
            }
            // Keeps a handle open across the death of the holder `args[2]` signals.
            "mutex-watch" => {
                let mutex = Mutex::open(path);
                println!("{}", mutex.try_take());
                hold_until(Path::new(&args[2]), Path::new(&args[3]));
                println!("{}", mutex.try_take());
            }
            "lock-hold" | "lock-hold-share-delete" => {
                let file = lock_file(path, args[0] == "lock-hold-share-delete");
                println!("{}", try_lock(&file, &args[2]));
                hold_until(Path::new(&args[3]), Path::new(&args[4]));
            }
            "lock-try" => println!("{}", try_lock(&lock_file(path, false), &args[2])),
            other => panic!("unknown mode {other}"),
        }
    }
}
