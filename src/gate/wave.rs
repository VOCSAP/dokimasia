//! Runs the commands of one wave at the same time. The workers only run their command: the
//! calling thread alone publishes the state of the run.

use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::contract::Failure;
use crate::runner::{Cancel, Run, Spec};

/// How often the user cancellation is passed on to the workers.
const POLL: Duration = Duration::from_millis(25);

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

/// Starts every command and returns once each one launched has ended. `publish` gets the
/// commands running, before each launch with the one about to start and after each end, and
/// what is known of every command; it failing, or a worker panicking, stops the running ones
/// and launches no other.
pub(super) fn run_wave(
    specs: &[Spec],
    user: &Cancel,
    execute: impl Fn(&Spec, &Cancel) -> Run + Sync,
    mut publish: impl FnMut(&[usize], &[Member]) -> Result<(), Failure>,
) -> Wave {
    const UNRECORDED: &str = "progress not recorded";
    // Raised for the user and for the gate alike; only the former ends the gate as interrupted.
    let stop = Cancel::new();
    let mut members: Vec<Member> = specs.iter().map(|_| Member::NotLaunched).collect();
    let mut active = Vec::new();
    let mut broken = None;
    thread::scope(|scope| {
        let (done, ended) = mpsc::channel();
        for (at, spec) in specs.iter().enumerate() {
            if user.is_cancelled() {
                break;
            }
            active.push(at);
            if let Err(failure) = publish(&active, &members) {
                broken = Some((UNRECORDED, failure));
                active.pop();
                break;
            }
            let (done, stop, execute) = (done.clone(), stop.clone(), &execute);
            scope.spawn(move || {
                let run = panic::catch_unwind(AssertUnwindSafe(|| execute(spec, &stop)));
                let _ = done.send((at, run));
            });
        }
        while !active.is_empty() {
            if user.is_cancelled() || broken.is_some() {
                stop.cancel();
            }
            let Ok((at, run)) = ended.recv_timeout(POLL) else {
                continue;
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
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::sleep;
    use std::time::Instant;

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
