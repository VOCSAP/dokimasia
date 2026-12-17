//! Samples what a running gate costs, publishes the last sample under its run id, and learns
//! the run into the project profile when it ends. What a killed gate published is learned by a
//! later admission.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::admission;
use crate::contract::{self, Failure};
use crate::gate_memory::{self, Availability, Observation, ProjectProfile, ResourceReport};
use crate::resources::{self, ResourceSnapshot};
use crate::runner;
use crate::state::{self, Liveness};

/// The peak counter never goes down, so this only bounds what a killed gate loses.
const INTERVAL: Duration = Duration::from_secs(1);

/// A sample older than this, or dated further ahead, is not read as the state of its gate.
/// It hides no reservation: its peak still counts, only the comparison waits or fails.
const STALE_AFTER: Duration = Duration::from_secs(5);

/// What the samples of a run are about, fixed when it starts.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    pub project_id: String,
    /// Canonical project root.
    pub root: String,
    /// Fingerprint of the plan.
    pub plan: String,
}

/// The last sample of a run. One thread writes it, atomically and outside the admission
/// transaction: a gate that asks for admission is refused while that is held.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sidecar {
    pub run_id: String,
    pub pid: u32,
    pub process_created: Option<u64>,
    pub subject: Subject,
    /// Counts the samples of this run.
    pub sequence: u64,
    pub sampled_at: String,
    /// The same instant, for its age; 0, hence stale, for a sample written without it.
    #[serde(default)]
    pub sampled_unix_ms: u64,
    /// No command had yet started the counting when the sample was taken.
    #[serde(default)]
    pub pending: bool,
    pub duration_s: f64,
    /// Highest committed memory of the gate's process tree so far; `None` with `unavailable`
    /// set when nothing was ever measured.
    pub peak_bytes: Option<u64>,
    pub cpu_user_s: Option<f64>,
    pub cpu_kernel_s: Option<f64>,
    /// Why the last sample failed.
    pub unavailable: Option<String>,
}

/// How much of the plan ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workload {
    /// No work directory was obtained: there is nothing to learn.
    NotStarted,
    Complete,
    /// Why the peak may fall short of what the whole plan takes.
    Partial(String),
}

impl Sidecar {
    fn new(run_id: &str, pid: u32, process_created: Option<u64>, subject: Subject) -> Sidecar {
        Sidecar {
            run_id: run_id.to_string(),
            pid,
            process_created,
            subject,
            sequence: 0,
            sampled_at: String::new(),
            sampled_unix_ms: 0,
            pending: false,
            duration_s: 0.0,
            peak_bytes: None,
            cpu_user_s: None,
            cpu_kernel_s: None,
            unavailable: None,
        }
    }

    /// A failed sample leaves the figures of the last good one.
    fn sample(&mut self, started: Instant) {
        self.sequence += 1;
        let now = SystemTime::now();
        self.sampled_at = state::rfc3339_utc(now);
        self.sampled_unix_ms = state::unix_ms(now);
        self.duration_s = started.elapsed().as_secs_f64();
        // Asked first: a command starting meanwhile must not turn a normal miss into a failure.
        let counted = runner::counting_started();
        self.measure(counted, resources::snapshot());
    }

    /// Records what the counter answered; `counted` says whether a command had started it.
    fn measure(&mut self, counted: bool, snapshot: Result<ResourceSnapshot, String>) {
        match snapshot {
            Ok(snapshot) => {
                self.peak_bytes = Some(snapshot.peak_memory_bytes);
                self.cpu_user_s = Some(snapshot.cpu_user.as_secs_f64());
                self.cpu_kernel_s = Some(snapshot.cpu_kernel.as_secs_f64());
                self.unavailable = None;
            }
            Err(why) => self.unavailable = Some(why),
        }
        self.pending = !counted && self.unavailable.is_some();
    }

    /// `None` when the sample is dated too far ahead to have an age.
    fn age_ms(&self, now_unix_ms: u64) -> Option<u64> {
        let ahead = self.sampled_unix_ms.saturating_sub(now_unix_ms);
        (u128::from(ahead) <= STALE_AFTER.as_millis())
            .then(|| now_unix_ms.saturating_sub(self.sampled_unix_ms))
    }

    fn stale(&self, now_unix_ms: u64) -> bool {
        self.age_ms(now_unix_ms)
            .is_none_or(|age| u128::from(age) > STALE_AFTER.as_millis())
    }

    /// Whether the figures were not left behind by a counter that failed once there was
    /// something to count.
    pub(crate) fn answered(&self) -> bool {
        self.unavailable.is_none() || self.pending
    }

    /// Whether the figures can be read as those of the gate now: answered, and fresh.
    pub(crate) fn usable(&self, now_unix_ms: u64) -> bool {
        self.answered() && !self.stale(now_unix_ms)
    }

    fn figures(&self) -> ResourceReport {
        ResourceReport {
            backend: gate_memory::BACKEND.to_string(),
            memory_metric: gate_memory::MEMORY_METRIC.to_string(),
            availability: match self.peak_bytes {
                Some(_) => Availability::Measured,
                None => Availability::Unavailable,
            },
            peak_memory_bytes: self.peak_bytes,
            cpu_user_s: self.cpu_user_s,
            cpu_kernel_s: self.cpu_kernel_s,
            sampled_at: Some(self.sampled_at.clone()),
            sample_age_ms: None,
            measurement_complete: false,
            workload_complete: false,
            stale: false,
            estimate_bytes: None,
            estimate_quality: None,
            over_estimate_bytes: None,
        }
    }

    /// What this sample says of a gate still running.
    pub(crate) fn report(&self, now_unix_ms: u64) -> ResourceReport {
        ResourceReport {
            sample_age_ms: self.age_ms(now_unix_ms),
            stale: self.stale(now_unix_ms),
            ..self.figures()
        }
    }

    /// `None` when nothing was measured.
    fn observation(&self, incomplete: Option<String>) -> Option<Observation> {
        Some(Observation {
            run_id: self.run_id.clone(),
            observed_at: self.sampled_at.clone(),
            duration_s: self.duration_s,
            peak_bytes: self.peak_bytes?,
            cpu_user_s: self.cpu_user_s?,
            cpu_kernel_s: self.cpu_kernel_s?,
            incomplete,
        })
    }
}

fn folder(home: &Path) -> PathBuf {
    home.join("admission").join("resources")
}

pub(crate) fn sidecar_path(home: &Path, run_id: &str) -> PathBuf {
    folder(home).join(format!("{run_id}.json"))
}

/// The last sample the gate holding the place of `run_id` has published, `None` where there
/// is none or it is another process's.
pub(crate) fn published(
    home: &Path,
    run_id: &str,
    pid: u32,
    process_created: Option<u64>,
) -> Option<Sidecar> {
    fs::read(sidecar_path(home, run_id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Sidecar>(&bytes).ok())
        .filter(|sample| {
            sample.run_id == run_id
                && sample.pid == pid
                && sample.process_created == process_created
        })
}

/// A lost sample only ages what is read of a running gate: the run is learned from its own
/// final one.
fn publish(home: &Path, sidecar: &Sidecar) {
    let _ = fs::create_dir_all(folder(home))
        .and_then(|()| contract::write_json_atomic(&sidecar_path(home, &sidecar.run_id), sidecar));
}

/// The sampling of the gate this process runs. Its sidecar goes with the place of a gate that
/// finished; left by any other, it is learned as an interrupted run once the process is gone.
pub struct Monitor {
    home: PathBuf,
    started: Instant,
    /// Dropped to stop the sampling thread.
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<Sidecar>>,
}

impl Monitor {
    pub fn start(home: &Path, run_id: &str, subject: Subject) -> Monitor {
        Monitor::start_probed(home, run_id, subject, || {})
    }

    /// `start`, running `before_publishing` between the first sample and its publication.
    pub(crate) fn start_probed(
        home: &Path,
        run_id: &str,
        subject: Subject,
        before_publishing: impl FnOnce(),
    ) -> Monitor {
        let pid = std::process::id();
        let mut sidecar = Sidecar::new(run_id, pid, state::process_created(pid), subject);
        let started = Instant::now();
        sidecar.sample(started);
        before_publishing();
        publish(home, &sidecar);
        let (stop, stopped) = mpsc::channel();
        let target = home.to_path_buf();
        let thread = thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(INTERVAL) {
                sidecar.sample(started);
                publish(&target, &sidecar);
            }
            sidecar
        });
        Monitor {
            home: home.to_path_buf(),
            started,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    fn join(&mut self) -> Option<Sidecar> {
        self.stop.take();
        self.thread.take()?.join().ok()
    }

    /// Takes the final sample, publishes it and learns the run. Returns a warning for the
    /// verdict, which nothing here changes, and what the run cost.
    pub fn finish(mut self, workload: Workload) -> (Option<String>, Option<ResourceReport>) {
        let Some(mut sidecar) = self.join() else {
            return (None, None);
        };
        match workload {
            Workload::NotStarted => {
                let report = sidecar.figures();
                // Nothing left for a later admission to learn, should the place outlive us.
                sidecar.peak_bytes = None;
                publish(&self.home, &sidecar);
                (None, Some(report))
            }
            workload => {
                sidecar.sample(self.started);
                publish(&self.home, &sidecar);
                let report = ResourceReport {
                    measurement_complete: sidecar.unavailable.is_none(),
                    workload_complete: workload == Workload::Complete,
                    ..sidecar.figures()
                };
                let incomplete = match (&sidecar.unavailable, workload) {
                    (Some(why), _) => Some(format!("the final sample failed: {why}")),
                    (None, Workload::Partial(why)) => Some(why),
                    (None, _) => None,
                };
                let warning = match sidecar.observation(incomplete) {
                    Some(observation) => admission::publication_transaction(&self.home)
                        .and_then(|_held| learn(&self.home, &sidecar.subject, observation))
                        .unwrap_or_else(|failure| {
                            Some(format!("this run was not learned: {}", failure.reason))
                        }),
                    None => sidecar
                        .unavailable
                        .map(|why| format!("memory profile: this run was not measured: {why}")),
                };
                (warning, Some(report))
            }
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.join();
    }
}

/// Adds one run to its project's profile, under the admission transaction. Returns what the
/// user should be told about the profile.
fn learn(
    home: &Path,
    subject: &Subject,
    observation: Observation,
) -> Result<Option<String>, Failure> {
    let root = Path::new(&subject.root);
    let mut profile = gate_memory::load(home, &subject.project_id, root)?
        .unwrap_or_else(|| ProjectProfile::new(root));
    let notice = profile.outdated_plan_version().map(|version| {
        format!(
            "memory profile: learned under plan version {version}, this build writes version {}: \
             exact peaks no longer apply, the project's highest is inherited",
            gate_memory::PLAN_VERSION
        )
    });
    profile.learn(&subject.plan, observation);
    profile.save(home, &subject.project_id)?;
    Ok(notice)
}

/// Learns what gates that ended without learning it left behind, as incomplete observations.
/// Only under the admission transaction. A sample that cannot be learned stays for a later one.
pub(crate) fn reap(home: &Path) {
    let Ok(entries) = fs::read_dir(folder(home)) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        // An atomic write leaves temporary files under another extension.
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let Some(sidecar) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Sidecar>(&bytes).ok())
        else {
            continue;
        };
        if state::liveness(sidecar.pid, sidecar.process_created) != Liveness::Dead {
            continue;
        }
        let why = "the gate ended without finishing".to_string();
        let learned = sidecar
            .observation(Some(why))
            .map(|observation| learn(home, &sidecar.subject, observation));
        if !matches!(learned, Some(Err(_))) {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::config;

    const GIB: u64 = 1 << 30;

    /// A state home and a project of its own.
    fn bench(name: &str) -> (PathBuf, Subject) {
        let home =
            std::env::temp_dir().join(format!("dokimasia-mon-{}-{name}", std::process::id()));
        // A process id can come back with the folder of an earlier run.
        for stale in [folder(&home), home.join("resources").join("gate")] {
            if let Ok(entries) = fs::read_dir(stale) {
                entries.flatten().for_each(|e| {
                    let _ = fs::remove_file(e.path());
                });
            }
        }
        let root = Path::new("/path/to/project");
        let subject = Subject {
            project_id: config::project_id(root),
            root: root.to_string_lossy().into_owned(),
            plan: "a".to_string(),
        };
        (home, subject)
    }

    /// The sample of a gate that held `peak_bytes`, running if `alive`.
    fn left(subject: &Subject, run_id: &str, alive: bool, peak_bytes: Option<u64>) -> Sidecar {
        let pid = std::process::id();
        // No process was created at time 1: this process id counts as reused.
        let created = if alive {
            state::process_created(pid)
        } else {
            Some(1)
        };
        Sidecar {
            sequence: 1,
            sampled_at: "2030-01-01T00:00:00Z".to_string(),
            peak_bytes,
            cpu_user_s: peak_bytes.map(|_| 1.0),
            cpu_kernel_s: peak_bytes.map(|_| 1.0),
            ..Sidecar::new(run_id, pid, created, subject.clone())
        }
    }

    fn learned(home: &Path, subject: &Subject) -> Option<ProjectProfile> {
        gate_memory::load(home, &subject.project_id, Path::new(&subject.root)).unwrap()
    }

    #[test]
    fn only_the_sample_of_an_ended_gate_is_learned_and_once() {
        let (home, subject) = bench("reap");
        let running = left(&subject, "running", true, Some(8 * GIB));
        let ended = left(&subject, "ended", false, Some(2 * GIB));
        publish(&home, &running);
        publish(&home, &ended);

        reap(&home);
        assert!(sidecar_path(&home, "running").is_file());
        assert!(!sidecar_path(&home, "ended").exists());
        let profile = learned(&home, &subject).unwrap();
        let known = &profile.plans["a"];
        assert_eq!(known.complete, None);
        let partial = known.partial.as_ref().unwrap();
        assert_eq!(
            (partial.run_id.as_str(), partial.peak_bytes),
            ("ended", 2 * GIB)
        );

        // Saved but not removed, the sample comes back.
        publish(&home, &ended);
        reap(&home);
        assert_eq!(learned(&home, &subject), Some(profile));
        assert!(!sidecar_path(&home, "ended").exists());
    }

    #[test]
    fn a_sample_without_its_instant_or_pending_flag_is_stale_and_still_reaped() {
        let (home, subject) = bench("undated");
        let ended = left(&subject, "ended", false, Some(2 * GIB));
        let mut undated = serde_json::to_value(&ended).unwrap();
        for field in ["sampled_unix_ms", "pending"] {
            undated.as_object_mut().unwrap().remove(field).unwrap();
        }
        fs::create_dir_all(folder(&home)).unwrap();
        fs::write(sidecar_path(&home, "ended"), undated.to_string()).unwrap();

        let read = published(&home, "ended", ended.pid, ended.process_created).unwrap();
        assert!(!read.usable(state::unix_ms(SystemTime::now())));
        reap(&home);
        assert!(!sidecar_path(&home, "ended").exists());
        let profile = learned(&home, &subject).unwrap();
        let partial = profile.plans["a"].partial.as_ref().unwrap();
        assert_eq!(partial.peak_bytes, 2 * GIB);
    }

    #[test]
    fn a_gate_that_never_started_teaches_nothing_even_to_a_later_admission() {
        let (home, subject) = bench("not-started");
        let monitor = Monitor::start(&home, "run", subject.clone());
        assert!(sidecar_path(&home, "run").is_file());
        assert_eq!(monitor.finish(Workload::NotStarted).0, None);
        assert_eq!(learned(&home, &subject), None);

        // Read once its process is gone.
        let path = sidecar_path(&home, "run");
        let mut left: Sidecar = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        left.process_created = Some(1);
        publish(&home, &left);
        reap(&home);
        assert!(!path.exists());
        assert_eq!(learned(&home, &subject), None);
    }

    /// Every folder under `home` and every file with its bytes, the sidecar of `run` apart.
    fn all_but_the_sidecar(home: &Path, run: &str) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let own = sidecar_path(home, run);
        let mut found = Vec::new();
        let mut folders = vec![home.to_path_buf()];
        while let Some(dir) = folders.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path.clone());
                    found.push((path, None));
                } else if path != own {
                    let bytes = fs::read(&path).unwrap();
                    found.push((path, Some(bytes)));
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn sampling_writes_nothing_but_the_sidecar() {
        let (home, subject) = bench("only-sidecar");
        let files = state::RunFiles::new(&state::runs_dir(&home), "run");
        fs::create_dir_all(files.state().parent().unwrap()).unwrap();
        fs::write(files.state(), r#"{"progress":"as the gate left it"}"#).unwrap();
        fs::create_dir_all(folder(&home)).unwrap();
        let before = all_but_the_sidecar(&home, "run");

        let monitor = Monitor::start(&home, "run", subject);
        let pid = std::process::id();
        let created = state::process_created(pid);
        let deadline = Instant::now() + Duration::from_secs(60);
        // Two samples of the thread, after the one `start` takes itself.
        while published(&home, "run", pid, created).is_none_or(|sample| sample.sequence < 3) {
            assert!(Instant::now() < deadline, "no third sample");
            thread::sleep(Duration::from_millis(50));
        }
        // Joins the thread, so no write is under way while the folders are read.
        drop(monitor);

        assert_eq!(all_but_the_sidecar(&home, "run"), before);
    }

    /// Its place is still held while the verdict is written.
    #[test]
    fn the_sample_of_a_finished_gate_stays_for_whoever_reads_its_place() {
        let (home, subject) = bench("finished");
        let monitor = Monitor::start(&home, "run", subject);
        monitor.finish(Workload::Complete);
        assert!(sidecar_path(&home, "run").is_file());
    }

    #[test]
    fn only_a_counter_failing_once_commands_ran_is_a_missing_measure() {
        let (home, subject) = bench("counter");
        let pid = std::process::id();
        let created = state::process_created(pid);
        let failed = |counted| {
            let mut sidecar = Sidecar::new("run", pid, created, subject.clone());
            sidecar.measure(counted, Err("no figure".to_string()));
            publish(&home, &sidecar);
            let read = published(&home, "run", pid, created).unwrap();
            (read.pending, read.usable(read.sampled_unix_ms))
        };
        // Nothing to read yet, then a counter that should have answered.
        assert_eq!(failed(false), (true, true));
        assert_eq!(failed(true), (false, false));
    }

    /// Through `Sidecar::sample`, which asks the runner whether the counting has started.
    #[test]
    fn a_sample_is_pending_only_while_no_command_has_started_the_counting() {
        use crate::runner::forced_counter::{Counter, force};

        let (home, subject) = bench("sampled");
        let pid = std::process::id();
        let created = state::process_created(pid);
        let sampled = |counter| {
            let _held = force(counter);
            let mut sidecar = Sidecar::new("run", pid, created, subject.clone());
            sidecar.sample(Instant::now());
            publish(&home, &sidecar);
            let read = published(&home, "run", pid, created).unwrap();
            (read.pending, read.usable(read.sampled_unix_ms))
        };
        assert_eq!(sampled(Counter::NoCommandYet), (true, true));
        assert_eq!(sampled(Counter::Failing), (false, false));
    }

    #[test]
    fn a_sample_with_no_measure_teaches_nothing() {
        let (home, subject) = bench("unmeasured");
        publish(&home, &left(&subject, "ended", false, None));
        reap(&home);
        assert!(!sidecar_path(&home, "ended").exists());
        assert_eq!(learned(&home, &subject), None);
    }

    #[test]
    fn a_sample_whose_profile_cannot_be_read_stays() {
        let (home, subject) = bench("broken");
        let profile = gate_memory::profile_path(&home, &subject.project_id).unwrap();
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        fs::write(&profile, "{").unwrap();
        publish(&home, &left(&subject, "ended", false, Some(GIB)));
        reap(&home);
        assert!(sidecar_path(&home, "ended").is_file());
        assert_eq!(fs::read_to_string(&profile).unwrap(), "{");
    }
}
