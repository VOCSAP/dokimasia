//! Runs the commands of one wave at the same time. The workers only run their command: the
//! calling thread alone publishes the state of the run.

use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread::{self, Scope};

use crate::contract::Failure;
use crate::runner::{Cancel, Run, Spec};

pub(super) enum Member {
    NotLaunched,
    Panicked,
    Ran(Run),
}

pub(super) struct Wave {
    /// One per command, in the order of the commands.
    pub members: Vec<Member>,
    /// Why the gate itself stopped the wave, under a short label.
    pub broken: Option<(&'static str, Failure)>,
}

type Job<'scope> = Box<dyn FnOnce() + Send + 'scope>;

fn start_thread<'scope>(scope: &'scope Scope<'scope, '_>, job: Job<'scope>) -> io::Result<()> {
    thread::Builder::new().spawn_scoped(scope, job).map(drop)
}

/// Starts every command and returns once each one launched has ended. `publish` gets the
/// commands running, before each launch with the one about to start and after each end, and
/// what is known of every command; it failing, a worker panicking or a thread not starting
/// stops the running ones and launches no other.
pub(super) fn run_wave(
    specs: &[Spec],
    user: &Cancel,
    execute: impl Fn(&Spec, &Cancel) -> Run + Sync,
    publish: impl FnMut(&[usize], &[Member]) -> Result<(), Failure>,
) -> Wave {
    run_wave_on(start_thread, specs, user, execute, publish)
}

fn run_wave_on(
    mut spawn: impl for<'scope, 'env> FnMut(&'scope Scope<'scope, 'env>, Job<'scope>) -> io::Result<()>,
    specs: &[Spec],
    user: &Cancel,
    execute: impl Fn(&Spec, &Cancel) -> Run + Sync,
    mut publish: impl FnMut(&[usize], &[Member]) -> Result<(), Failure>,
) -> Wave {
    const UNRECORDED: &str = "progress not recorded";
    // Raised for the user and for the gate alike; only the former ends the gate as interrupted.
    let stop = user.child();
    let mut members: Vec<Member> = specs.iter().map(|_| Member::NotLaunched).collect();
    let mut active = Vec::new();
    let mut broken = None;
    thread::scope(|scope| {
        let (done, ended) = mpsc::channel();
        let mut next = 0;
        // `next` is published as running and not launched yet.
        let mut announced = false;
        loop {
            if broken.is_some() {
                stop.cancel();
            }
            let launching = next < specs.len() && !stop.is_cancelled();
            if announced && !launching {
                active.pop();
                announced = false;
            }
            // The ends already queued are read before anything more is launched.
            let (at, run) = match ended.try_recv() {
                Ok(end) => end,
                Err(_) if launching && !announced => {
                    active.push(next);
                    match publish(&active, &members) {
                        Ok(()) => announced = true,
                        Err(failure) => {
                            broken = Some((UNRECORDED, failure));
                            active.pop();
                        }
                    }
                    continue;
                }
                Err(_) if launching => {
                    let (done, stop, execute) = (done.clone(), stop.clone(), &execute);
                    let (at, spec) = (next, &specs[next]);
                    let job = Box::new(move || {
                        let run = panic::catch_unwind(AssertUnwindSafe(|| execute(spec, &stop)));
                        let _ = done.send((at, run));
                    });
                    match spawn(scope, job) {
                        Ok(()) => next += 1,
                        Err(e) => {
                            const UNSTARTED: &str = "a step worker could not be started";
                            let failure = super::environment(format!("{UNSTARTED}: {e}"));
                            broken = Some((UNSTARTED, failure));
                            active.pop();
                        }
                    }
                    announced = false;
                    continue;
                }
                Err(_) if active.is_empty() => break,
                Err(_) => match ended.recv() {
                    Ok(end) => end,
                    Err(_) => break,
                },
            };
            active.retain(|&running| running != at);
            match run {
                Ok(run) => {
                    members[at] = Member::Ran(run);
                    if broken.is_none()
                        && let Err(failure) = publish(&active, &members)
                    {
                        broken = Some((UNRECORDED, failure));
                    }
                }
                Err(_) => {
                    members[at] = Member::Panicked;
                    broken.get_or_insert_with(|| {
                        let failure = super::environment("a step worker panicked");
                        ("a step worker panicked", failure)
                    });
                }
            }
        }
    });
    Wave { members, broken }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::contract::ExitCode;
    use crate::runner::{EnvPolicy, Outcome, Output};

    fn command(name: &str) -> Spec {
        Spec {
            argv: vec![OsString::from(name)],
            cwd: PathBuf::new(),
            env: EnvPolicy::default(),
            timeout: None,
            output: Output::Discard,
        }
    }

    fn ran(outcome: Outcome) -> Run {
        Run {
            outcome,
            duration: Duration::ZERO,
            log_truncated: false,
            pid: None,
            resources: Err("not measured".to_string()),
            memory_limit_hit: false,
            stdout: Vec::new(),
            stderr: Vec::new(),
            capture_truncated: false,
            cleanup_error: None,
        }
    }

    fn until_stopped(stop: &Cancel) -> Run {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !stop.is_cancelled() {
            assert!(Instant::now() < deadline, "never stopped");
            sleep(Duration::from_millis(5));
        }
        ran(Outcome::Interrupted)
    }

    fn outcomes(wave: &Wave) -> Vec<String> {
        wave.members
            .iter()
            .map(|member| match member {
                Member::NotLaunched => "not launched".to_string(),
                Member::Panicked => "panicked".to_string(),
                Member::Ran(run) => format!("{:?}", run.outcome),
            })
            .collect()
    }

    #[test]
    fn a_panicking_worker_stops_its_sisters_and_is_no_user_interruption() {
        let user = Cancel::new();
        let started = AtomicBool::new(false);
        let wave = run_wave(
            &[command("stays"), command("panics")],
            &user,
            |spec, stop| {
                if spec.argv[0] == "stays" {
                    started.store(true, Ordering::SeqCst);
                    return until_stopped(stop);
                }
                while !started.load(Ordering::SeqCst) {
                    sleep(Duration::from_millis(5));
                }
                panic!("injected worker panic")
            },
            |_, _| Ok(()),
        );
        assert_eq!(outcomes(&wave), ["Interrupted", "panicked"]);
        let (_, failure) = wave.broken.expect("a broken wave");
        assert_eq!(failure.code, ExitCode::Environment);
        assert!(failure.reason.contains("panicked"), "{}", failure.reason);
        assert!(!user.is_cancelled());
    }

    #[cfg(windows)]
    #[test]
    fn a_panicking_worker_stops_the_process_tree_of_its_sister_and_keeps_its_log() {
        let dir = std::env::temp_dir().join(format!(
            "dokimasia-unit-{}-{:x}-panic-tree",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (pids, log) = (dir.join("tree.pids"), dir.join("sister.log"));
        let probe = crate::gate::tests::probe_exe();
        let sister = Spec {
            argv: vec![
                probe.into(),
                "tree".into(),
                pids.clone().into(),
                "stay".into(),
            ],
            cwd: dir.clone(),
            env: EnvPolicy {
                inherit: true,
                ..Default::default()
            },
            timeout: Some(Duration::from_secs(30)),
            output: Output::Log(log.clone()),
        };
        let recorded = || std::fs::read_to_string(&pids).unwrap_or_default();
        let wave = run_wave(
            &[sister, command("panics")],
            &Cancel::new(),
            |spec, stop| {
                if spec.argv[0] != "panics" {
                    return crate::runner::run_until(spec, stop, None);
                }
                let deadline = Instant::now() + Duration::from_secs(20);
                while recorded().lines().count() < 2 {
                    assert!(Instant::now() < deadline, "no tree");
                    sleep(Duration::from_millis(5));
                }
                panic!("injected worker panic")
            },
            |_, _| Ok(()),
        );

        assert_eq!(outcomes(&wave), ["Interrupted", "panicked"]);
        assert!(log.is_file());
        let alive = |line: &str| {
            let (pid, created) = line.split_once(' ').unwrap();
            crate::state::process_alive(pid.parse().unwrap(), Some(created.parse().unwrap()))
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while recorded().lines().any(alive) {
            assert!(Instant::now() < deadline, "tree alive: {}", recorded());
            sleep(Duration::from_millis(20));
        }
    }

    fn refuses_call(refused: usize) -> impl FnMut(&[usize], &[Member]) -> Result<(), Failure> {
        let mut calls = 0;
        move |_, _| {
            calls += 1;
            if calls == refused {
                Err(Failure::new(ExitCode::Environment, "unwritable"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn a_publication_refused_before_a_launch_stops_the_others_and_launches_no_more() {
        let user = Cancel::new();
        let specs = [command("a"), command("b"), command("c")];
        let wave = run_wave(
            &specs,
            &user,
            |_, stop| until_stopped(stop),
            refuses_call(2),
        );
        assert_eq!(
            outcomes(&wave),
            ["Interrupted", "not launched", "not launched"]
        );
        assert_eq!(wave.broken.expect("a broken wave").1.reason, "unwritable");
        assert!(!user.is_cancelled());
    }

    #[test]
    fn a_publication_refused_on_a_completion_stops_the_members_still_running() {
        let specs = [command("stays"), command("ends")];
        // Two launches are published, then the first completion.
        let wave = run_wave(
            &specs,
            &Cancel::new(),
            |spec, stop| {
                if spec.argv[0] == "stays" {
                    until_stopped(stop)
                } else {
                    ran(Outcome::Exited { code: 0 })
                }
            },
            refuses_call(3),
        );
        assert_eq!(outcomes(&wave), ["Interrupted", "Exited { code: 0 }"]);
        assert!(wave.broken.is_some());
    }

    /// Raises its flag as its thread ends, after all the thread ran.
    struct AtThreadEnd(Arc<AtomicBool>);

    impl Drop for AtThreadEnd {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    thread_local! {
        static AT_THREAD_END: RefCell<Option<AtThreadEnd>> = const { RefCell::new(None) };
    }

    #[test]
    fn a_cancellation_raised_by_a_publication_keeps_that_member_from_its_launch() {
        let user = Cancel::new();
        let second_ran = AtomicBool::new(false);
        let wave = run_wave(
            &[command("first"), command("second")],
            &user,
            |spec, stop| {
                if spec.argv[0] == "second" {
                    second_ran.store(true, Ordering::SeqCst);
                }
                until_stopped(stop)
            },
            |active, _| {
                if active == [0, 1] {
                    user.cancel();
                }
                Ok(())
            },
        );
        assert!(
            !second_ran.load(Ordering::SeqCst),
            "launched once cancelled"
        );
        assert_eq!(outcomes(&wave), ["Interrupted", "not launched"]);
        assert!(wave.broken.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_cancellation_as_a_worker_starts_keeps_its_process_from_running() {
        let marker = format!("dokimasia-unit-{}-wave-cancelled", std::process::id());
        let mut second = command("cmd");
        second.argv = ["cmd", "/c", &format!("echo ran>{marker}")]
            .map(OsString::from)
            .to_vec();
        second.cwd = std::env::temp_dir();
        second.env.inherit = true;
        let user = Cancel::new();
        let second_ended = AtomicBool::new(false);
        let mut asked = 0;
        let wave = run_wave_on(
            |scope, job| {
                asked += 1;
                if asked < 2 {
                    return start_thread(scope, job);
                }
                user.cancel();
                start_thread(scope, job)?;
                // Holds the coordinator: only the token the worker has can stop its command.
                let deadline = Instant::now() + Duration::from_secs(20);
                while !second_ended.load(Ordering::SeqCst) {
                    assert!(Instant::now() < deadline, "the second never ended");
                    sleep(Duration::from_millis(5));
                }
                Ok(())
            },
            &[command("first"), second],
            &user,
            |spec, stop| {
                if spec.argv[0] == "first" {
                    return until_stopped(stop);
                }
                let run = crate::runner::run(spec, stop);
                second_ended.store(true, Ordering::SeqCst);
                run
            },
            |_, _| Ok(()),
        );
        assert!(!std::env::temp_dir().join(marker).exists(), "it ran");
        let Member::Ran(run) = &wave.members[1] else {
            panic!("{:?}", outcomes(&wave));
        };
        assert_eq!((&run.outcome, run.pid), (&Outcome::Interrupted, None));
        assert!(wave.broken.is_none());
    }

    #[test]
    fn a_panic_already_queued_keeps_the_next_members_from_their_launch() {
        let sent = Arc::new(AtomicBool::new(false));
        let launched = AtomicBool::new(false);
        let wave = run_wave(
            &[command("panics"), command("second"), command("third")],
            &Cancel::new(),
            |spec, stop| {
                if spec.argv[0] == "panics" {
                    AT_THREAD_END.set(Some(AtThreadEnd(Arc::clone(&sent))));
                    panic!("injected worker panic")
                }
                launched.store(true, Ordering::SeqCst);
                until_stopped(stop)
            },
            |active, _| {
                if active.contains(&1) {
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while !sent.load(Ordering::SeqCst) {
                        assert!(Instant::now() < deadline, "the first never ended");
                        sleep(Duration::from_millis(5));
                    }
                }
                Ok(())
            },
        );
        assert!(!launched.load(Ordering::SeqCst), "launched after a panic");
        assert_eq!(
            outcomes(&wave),
            ["panicked", "not launched", "not launched"]
        );
        assert!(wave.broken.is_some());
    }

    #[test]
    fn a_worker_thread_the_system_refuses_stops_its_sisters_as_an_environment_failure() {
        let user = Cancel::new();
        let mut asked = 0;
        let wave = run_wave_on(
            |scope, job| {
                asked += 1;
                if asked == 2 {
                    return Err(io::Error::other("no more threads"));
                }
                start_thread(scope, job)
            },
            &[command("stays"), command("refused"), command("third")],
            &user,
            |_, stop| until_stopped(stop),
            |_, _| Ok(()),
        );
        assert_eq!(
            outcomes(&wave),
            ["Interrupted", "not launched", "not launched"]
        );
        let (_, failure) = wave.broken.expect("a broken wave");
        assert_eq!(failure.code, ExitCode::Environment);
        assert!(
            failure.reason.contains("no more threads"),
            "{}",
            failure.reason
        );
        assert!(!user.is_cancelled());
    }

    #[test]
    fn a_publication_lists_the_members_running_in_their_order() {
        let mut published = Vec::new();
        let mut known_ended = Vec::new();
        let first_ended = AtomicBool::new(false);
        let wave = run_wave(
            &[command("last"), command("first")],
            &Cancel::new(),
            |spec, _| {
                if spec.argv[0] == "last" {
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while !first_ended.load(Ordering::SeqCst) {
                        assert!(Instant::now() < deadline, "the other never ran");
                        sleep(Duration::from_millis(5));
                    }
                }
                ran(Outcome::Exited { code: 0 })
            },
            |active, members| {
                if published.len() >= 2 && active == [0] {
                    first_ended.store(true, Ordering::SeqCst);
                }
                published.push(active.to_vec());
                let ended: Vec<usize> = (0..members.len())
                    .filter(|&at| matches!(members[at], Member::Ran(_)))
                    .collect();
                known_ended.push(ended);
                Ok(())
            },
        );
        assert!(wave.broken.is_none());
        assert_eq!(published, [vec![0], vec![0, 1], vec![0], vec![]]);
        assert_eq!(known_ended, [vec![], vec![], vec![1], vec![0, 1]]);
    }
}
