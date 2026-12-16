mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{in_child_with_env, probe_exe, scratch};
use dokimasia::config::{self, EnvSection};
use dokimasia::doctor::{self, Probe, SystemProbe, UserSource};
use dokimasia::runner::Cancel;
use dokimasia::state::{LogKind, RunFiles};

fn system_probe(dir: &Path, env: &EnvSection) -> SystemProbe {
    SystemProbe {
        logs: Some(RunFiles::new(&dir.join("runs"), "run")),
        env: doctor::env_policy(env),
        cancel: Cancel::new(),
    }
}

fn tool_log(probe: &SystemProbe) -> PathBuf {
    probe.logs.as_ref().unwrap().log(LogKind::Toolchain, "tool")
}

fn probe_argv(args: &[&str]) -> Vec<String> {
    let mut argv = vec![probe_exe().display().to_string()];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    argv
}

#[test]
fn probe_reads_stdout_only_and_leaves_no_log_when_green() {
    let dir = scratch("stdout");
    let probe = system_probe(&dir, &EnvSection::default());
    let got = probe
        .output("tool", &probe_argv(&["both-streams"]), &dir)
        .unwrap();
    assert_eq!(got, "from stdout");
    assert!(
        !tool_log(&probe).exists(),
        "a green probe wrote {}",
        tool_log(&probe).display()
    );
}

#[test]
fn missing_probe_program_leaves_no_toolchain_log() {
    let dir = scratch("unstarted");
    let probe = system_probe(&dir, &EnvSection::default());
    let argv = ["dokimasia-no-such-program".to_string()];

    let refused = probe.output("tool", &argv, &dir).unwrap_err();

    assert!(!tool_log(&probe).exists(), "{refused}");
    assert!(
        refused.ends_with("(log not written: command was not started)"),
        "{refused}"
    );
}

#[test]
fn failed_probe_keeps_its_output_in_the_log() {
    let dir = scratch("red");
    let probe = system_probe(&dir, &EnvSection::default());
    assert!(
        probe
            .output("tool", &probe_argv(&["exit", "4"]), &dir)
            .is_err()
    );
    assert!(tool_log(&probe).is_file());
}

#[test]
fn probe_applies_the_project_env_purge() {
    // Not a reserved prefix: those never reach a child, whatever the project purges.
    const SECRET: &str = "PROBE_SECRET_TOKEN";
    const KEPT: &str = "PROBE_KEPT_VALUE";
    if !in_child_with_env(
        "probe_applies_the_project_env_purge",
        &[(SECRET, "leaked"), (KEPT, "inherited")],
    ) {
        return;
    }
    let dir = scratch("purge");
    let env = EnvSection {
        purge_prefixes: vec!["PROBE_SECRET_".to_string()],
        ..EnvSection::default()
    };
    let probe = system_probe(&dir, &env);
    let got = probe.output("tool", &probe_argv(&["env-or-fail", SECRET]), &dir);
    assert_eq!(got, Ok("clean".to_string()));
    let got = probe.output("tool", &probe_argv(&["env", KEPT]), &dir);
    assert_eq!(got, Ok("inherited".to_string()));
}

struct FixedProbe;

impl Probe for FixedProbe {
    fn output(&self, _name: &str, _argv: &[String], _cwd: &Path) -> Result<String, String> {
        Ok("1.0".to_string())
    }

    fn locate(&self, program: &str) -> Result<PathBuf, String> {
        Ok(PathBuf::from(program))
    }
}

fn equals_file_check(root: &Path, file: &str) -> doctor::Check {
    let text = format!(
        "schema = 1\ntoolchain = [{{ name = \"tool\", probe = [\"tool\"], equals_file = {file:?} }}]"
    );
    let config = config::parse(text.as_bytes()).unwrap();
    let project = doctor::Project {
        root,
        config: &config,
    };
    let report = doctor::run(
        Ok(Some(&project)),
        &UserSource::Absent(root.join("none")),
        &FixedProbe,
    );
    report
        .checks
        .into_iter()
        .find(|check| check.name == "toolchain tool")
        .unwrap()
}

#[test]
fn equals_file_outside_the_project_is_refused_without_reading_it() {
    let outer = scratch("confine");
    let root = outer.join("project");
    fs::create_dir(&root).unwrap();
    fs::write(outer.join("secret.txt"), "TOP-SECRET-CONTENT").unwrap();
    fs::write(root.join(".tool-version"), "1.0").unwrap();

    assert!(equals_file_check(&root, ".tool-version").ok);
    let absolute = outer.join("secret.txt").display().to_string();
    for file in ["../secret.txt", "./../secret.txt", absolute.as_str()] {
        let check = equals_file_check(&root, file);
        assert!(!check.ok, "{file} accepted");
        assert!(
            !check.detail.contains("TOP-SECRET"),
            "{file} leaked: {}",
            check.detail
        );
    }
}
