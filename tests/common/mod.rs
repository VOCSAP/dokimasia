#![allow(dead_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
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
