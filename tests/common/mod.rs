#![allow(dead_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The `probe_child` example that `cargo test` builds. Its directory depends on the cargo
/// build-dir layout, so it is searched in the ancestors of the test executable.
pub fn probe_exe() -> PathBuf {
    let exe = env::current_exe().expect("test exe");
    let name = format!("probe_child{}", env::consts::EXE_SUFFIX);
    exe.ancestors()
        .map(|dir| dir.join("examples").join(&name))
        .find(|probe| probe.is_file())
        .unwrap_or_else(|| {
            panic!(
                "no examples/{name} above {}: build it with cargo test",
                exe.display()
            )
        })
}

/// Runs the test `name` of this binary again in a process born with `vars`: outside Windows,
/// changing the environment is unsound while other threads read it. `true` in that process,
/// which is to run the body of the test.
pub fn in_child_with_env(name: &str, vars: &[(&str, &str)]) -> bool {
    if vars
        .iter()
        .all(|(key, value)| env::var_os(key).is_some_and(|got| got == *value))
    {
        return true;
    }
    let child = Command::new(env::current_exe().expect("test exe"))
        .args(["--exact", name])
        .envs(vars.iter().copied())
        .output()
        .expect("test child");
    let stdout = String::from_utf8_lossy(&child.stdout);
    // A name no test has runs nothing and still succeeds.
    assert!(
        child.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&child.stderr)
    );
    false
}

/// A fresh directory under the temp dir; tests never delete, the temp dir owner does.
pub fn scratch(name: &str) -> PathBuf {
    // The clock alone gives the same stamp to two threads now and then.
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = env::temp_dir().join(format!(
        "dokimasia-it-{}-{nanos:x}-{call}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A junction on Windows, which needs no privilege; a symbolic link elsewhere.
pub fn link_folder(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink {}", link.display());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

pub fn read_pids(pidfile: &Path) -> Vec<(u32, u64)> {
    fs::read_to_string(pidfile)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
        .collect()
}

pub fn wait_for_pids(pidfile: &Path, count: usize) -> Vec<(u32, u64)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let pids = read_pids(pidfile);
        if pids.len() >= count || Instant::now() > deadline {
            return pids;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Processes of `pids` still running after a 3 s grace period, identity checked by creation time.
pub fn survivors(pids: &[(u32, u64)]) -> Vec<u32> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let alive: Vec<u32> = pids
            .iter()
            .filter(|(pid, created)| dokimasia::state::process_alive(*pid, Some(*created)))
            .map(|(pid, _)| *pid)
            .collect();
        if alive.is_empty() || Instant::now() > deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
