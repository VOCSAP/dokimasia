use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use clap::{CommandFactory, Parser, Subcommand};
use serde::Serialize;

use crate::config::{self, Config};
use crate::contract::{self, Cleanup, Envelope, ExitCode, Failure, Project, TOOL_VERSION, Verdict};
use crate::git_source::Source;
use crate::runner::Cancel;
use crate::{doctor, gate, lot, schema, state, user_config};

#[derive(Debug, Parser)]
#[command(name = "dokimasia", version, about, disable_help_subcommand = true)]
pub struct Cli {
    /// Also write the full JSON result to this file.
    #[arg(long, global = true, value_name = "FILE")]
    pub json: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Freeze or check a named set of files.
    #[command(subcommand)]
    Lot(LotCommand),
    /// Run the gate in a disposable clone, or read back a run with `gate status <run_id>`.
    Gate(GateArgs),
    /// Print the JSON Schema of a command result or of the config file.
    Schema { target: String },
    /// Check the toolchain and prerequisites.
    Doctor,
    /// Print help; `--agent` prints the short reference meant for coding agents.
    Help {
        #[arg(long)]
        agent: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum LotCommand {
    Freeze {
        name: String,
        files: Vec<PathBuf>,
        /// Add the files changed against HEAD and the untracked ones.
        #[arg(long)]
        from_diff: bool,
    },
    Check {
        name: String,
    },
}

/// Exactly one of `--manifest`, `--files` and `--no-lot`; checked by `gate_request` so the
/// refusal still writes its `--json` envelope.
#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct GateArgs {
    #[command(subcommand)]
    pub status: Option<GateCommand>,
    /// Commit to test; HEAD of the checkout by default.
    #[arg(long)]
    pub base: Option<String>,
    /// Lot frozen with `lot freeze`.
    #[arg(long, value_name = "LOT")]
    pub manifest: Option<String>,
    /// Files of the checkout to overlay, frozen now.
    #[arg(long, num_args = 1.., value_name = "FILE")]
    pub files: Vec<PathBuf>,
    /// Test the base alone.
    #[arg(long)]
    pub no_lot: bool,
    #[arg(long, value_enum, default_value_t = gate::BaselineMode::RerunFailing)]
    pub baseline: gate::BaselineMode,
    /// Keep the work directory.
    #[arg(long)]
    pub keep: bool,
    /// Wait up to this many seconds for another gate to finish.
    #[arg(long, value_name = "SECONDS")]
    pub wait: Option<u64>,
    /// Existing directory to work in; it is never removed.
    #[arg(long, value_name = "DIR")]
    pub work: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum GateCommand {
    /// Current state or final summary of a run.
    Status { run_id: String },
}

pub const AGENT_HELP: &str = "\
dokimasia: deterministic verification runs; every command prints at most 20 lines.

Usage
  dokimasia lot freeze <name> <file>... [--from-diff]  freeze md5 + size of a lot
  dokimasia lot check <name>                          compare the lot to its freeze
  dokimasia gate (--manifest <lot> | --files <f>... | --no-lot) [--base <sha>]
                 [--keep] [--wait <s>] [--work <dir>]  run the gate in a disposable clone
  dokimasia gate status <run_id>                      state or final summary of a run
  dokimasia doctor                                    toolchain, CLI version, gh
  dokimasia schema <target>                           JSON Schema (config, lot, lot-check, gate, ...)
  dokimasia help --agent                              this reference
  --json <file>   also write the full JSON envelope (atomic write)

Exit codes
  0  green: lot identical, all checks passed
  1  red: failing test or step, surviving mutant
  2  usage or invalid config; unknown lot
  3  environment: toolchain, requires/pin, gh
  4  integrity: lot drift, non-conforming restore
  5  busy: lock held, CI still running
  6  nothing to read: no CI run
  130 interrupted, children killed by PID

Files
  config     dokimasia.toml, searched from the cwd upward
  user       $DOKIMASIA_HOME/config.toml: machine-local [scratch] create/remove
  state      $DOKIMASIA_HOME, else the local data dir; flat files only
  lots       lots/<project-id>.<name>.json
  results    lot and doctor write their envelope only where --json points;
             a failed command still writes it, with verdict error and reason
  runs       gate writes runs/<run_id>.verdict.json, .summary.txt, then .done

Rules
  --from-diff reads git status and ls-files; it never diffs the worktree.
  A lot freeze records modified, new and deleted files; check reports
  changed, missing and reappeared files.
";

struct Outcome<R> {
    lines: Vec<String>,
    result: R,
    code: ExitCode,
}

struct Opened {
    root: PathBuf,
    config: Config,
    project: Project,
}

pub fn run(cli: Cli) -> Result<ExitCode, Failure> {
    let started = (SystemTime::now(), Instant::now());
    let mut failure_json = cli.json.clone();
    let kind = kind(&cli.command);
    let mut project = None;
    Cancel::on_console_interrupt()
        .map_err(|e| Failure::new(ExitCode::Environment, e))
        .and_then(|cancel| execute(cli, started, &mut project, &mut failure_json, &cancel))
        .inspect_err(|failure| {
            if let Some(path) = &failure_json {
                write_failure(path, kind, project.clone(), started, failure);
            }
        })
}

/// `project` is set as soon as the config is open, for the envelope of a later failure;
/// `failure_json` is cleared when that envelope must not be written where `--json` points.
/// A command that finds `cancel` raised at its end exits `Interrupted`.
fn execute(
    cli: Cli,
    started: (SystemTime, Instant),
    project: &mut Option<Project>,
    failure_json: &mut Option<PathBuf>,
    cancel: &Cancel,
) -> Result<ExitCode, Failure> {
    let cwd = std::env::current_dir()
        .map_err(|e| Failure::new(ExitCode::Environment, format!("current directory: {e}")))?;
    match cli.command {
        Command::Help { agent } => {
            if agent {
                print!("{AGENT_HELP}");
            } else {
                Cli::command().print_long_help().ok();
            }
            Ok(ExitCode::Green)
        }
        Command::Schema { target } => {
            let schema = schema::schema_for(&target)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&schema).unwrap_or_default()
            );
            Ok(ExitCode::Green)
        }
        Command::Doctor => {
            let opened = config::discover(&cwd)
                .ok()
                .map(|path| open_config(&path))
                .transpose();
            let project = match &opened {
                Ok(o) => Ok(o.as_ref().map(|o| doctor::Project {
                    root: &o.root,
                    config: &o.config,
                })),
                Err(f) => Err(f.reason.as_str()),
            };
            let run_id = state::new_run_id("doctor", started.0);
            let home = state::home();
            let user = match &home {
                Ok(home) => match user_config::load(home) {
                    Ok(Some(loaded)) => doctor::UserSource::Loaded(loaded),
                    Ok(None) => doctor::UserSource::Absent(user_config::path(home)),
                    Err(f) => doctor::UserSource::Invalid(f.reason),
                },
                Err(f) => doctor::UserSource::Unavailable(f.reason.clone()),
            };
            let runs = match &home {
                Ok(home) => state::runs_dir(home),
                Err(_) => std::env::temp_dir(),
            };
            let probe = doctor::SystemProbe {
                logs: state::RunFiles::new(&runs, &run_id),
                cancel: cancel.clone(),
                env: opened
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|o| doctor::env_policy(&o.config.env))
                    .unwrap_or_default(),
            };
            let report = doctor::run(
                project.as_ref().map(Option::as_ref).map_err(|r| *r),
                &user,
                &probe,
            );
            let code = if cancel.is_cancelled() {
                ExitCode::Interrupted
            } else {
                report.exit_code()
            };
            let outcome = Outcome {
                lines: report.summary(),
                result: report,
                code,
            };
            finish(
                cli.json.as_deref(),
                "doctor",
                run_id,
                opened.ok().flatten().map(|o| o.project),
                started,
                outcome,
            )
        }
        Command::Gate(args) => {
            if let Some(GateCommand::Status { run_id }) = &args.status {
                return gate::status(run_id, cli.json.as_deref());
            }
            let request = gate_request(args)?;
            let opened = open_project(&cwd, project)?;
            if let Some(path) = cli.json.as_deref() {
                gate::refuse_json_in_source(&opened.root, &cwd, path).inspect_err(|_| {
                    *failure_json = None;
                })?;
            }
            gate::run(
                gate::Gated {
                    root: &opened.root,
                    config: &opened.config,
                    project: &opened.project,
                },
                &cwd,
                request,
                cli.json.as_deref(),
                started,
                cancel,
            )
        }
        Command::Lot(command) => {
            let opened = open_project(&cwd, project)?;
            let store = lot::Store {
                dir: state::home()?.join("lots"),
                project_id: opened.project.id.clone(),
            };
            match command {
                LotCommand::Freeze {
                    name,
                    files,
                    from_diff,
                } => {
                    let manifest = freeze(&opened, &store, &cwd, &name, &files, from_diff)?;
                    let outcome = Outcome {
                        lines: vec![lot::freeze_summary(&manifest)],
                        result: manifest,
                        code: ExitCode::Green,
                    };
                    finish(
                        cli.json.as_deref(),
                        "lot-freeze",
                        state::new_run_id("lot-freeze", started.0),
                        Some(opened.project),
                        started,
                        outcome,
                    )
                }
                LotCommand::Check { name } => {
                    let head = Source::open(&opened.root)?.rev_parse("HEAD")?;
                    let result = lot::check(&store, &opened.root, &head, &name)?;
                    let outcome = Outcome {
                        lines: lot::check_summary(&result),
                        code: result.exit_code(),
                        result,
                    };
                    finish(
                        cli.json.as_deref(),
                        "lot-check",
                        state::new_run_id("lot-check", started.0),
                        Some(opened.project),
                        started,
                        outcome,
                    )
                }
            }
        }
    }
}

fn freeze(
    opened: &Opened,
    store: &lot::Store,
    cwd: &Path,
    name: &str,
    files: &[PathBuf],
    from_diff: bool,
) -> Result<lot::LotManifest, Failure> {
    if files.is_empty() && !from_diff {
        return Err(Failure::new(
            ExitCode::Usage,
            "lot freeze: give files or --from-diff",
        ));
    }
    let source = Source::open(&opened.root)?;
    let base = source.rev_parse("HEAD")?;
    let prefix = lot::project_prefix(&source, &opened.root)?;
    let tracked: HashSet<PathBuf> = lot::under_prefix(source.tracked_files()?, &prefix)
        .into_iter()
        .collect();
    let mut all: Vec<PathBuf> = files.iter().map(|f| cwd.join(f)).collect();
    if from_diff {
        all.extend(lot::from_diff(&source, &prefix)?);
    }
    let created_at = state::rfc3339_utc(SystemTime::now());
    lot::freeze(store, &opened.root, &base, name, &all, &tracked, created_at)
}

fn gate_request(args: GateArgs) -> Result<gate::Request, Failure> {
    let lot = match (args.manifest, args.files.is_empty(), args.no_lot) {
        (Some(name), true, false) => gate::LotRequest::Manifest(name),
        (None, false, false) => gate::LotRequest::Files(args.files),
        (None, true, true) => gate::LotRequest::None,
        _ => {
            return Err(Failure::new(
                ExitCode::Usage,
                "gate: give exactly one of --manifest, --files and --no-lot",
            ));
        }
    };
    Ok(gate::Request {
        base: args.base,
        lot,
        baseline: args.baseline,
        keep: args.keep,
        wait: args.wait,
        work: args.work,
    })
}

fn open_config(path: &Path) -> Result<Opened, Failure> {
    let bytes = fs::read(path)
        .map_err(|e| Failure::new(ExitCode::Usage, format!("{}: {e}", path.display())))?;
    let config = config::parse(&bytes)
        .map_err(|f| Failure::new(f.code, format!("{}: {}", path.display(), f.reason)))?;
    let root = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let project = Project {
        root: root.display().to_string(),
        id: config::project_id(&root),
        config_md5: config::md5_hex(&bytes),
    };
    Ok(Opened {
        root,
        config,
        project,
    })
}

fn open_project(cwd: &Path, project: &mut Option<Project>) -> Result<Opened, Failure> {
    let opened = open_config(&config::discover(cwd)?)?;
    *project = Some(opened.project.clone());
    config::check_version(&opened.config, TOOL_VERSION)?;
    Ok(opened)
}

fn finish<R: Serialize>(
    json: Option<&Path>,
    kind: &str,
    run_id: String,
    project: Option<Project>,
    started: (SystemTime, Instant),
    outcome: Outcome<R>,
) -> Result<ExitCode, Failure> {
    for line in contract::cap_summary(outcome.lines) {
        println!("{line}");
    }
    if let Some(path) = json {
        let envelope = envelope(
            kind,
            run_id,
            project,
            started,
            outcome.code,
            None,
            outcome.result,
        );
        contract::write_json_atomic(path, &envelope)
            .map_err(|e| Failure::new(ExitCode::Environment, format!("{}: {e}", path.display())))?;
    }
    Ok(outcome.code)
}

/// Replaces whatever sits at `path`, so an earlier result is never read as this one.
fn write_failure(
    path: &Path,
    kind: &str,
    project: Option<Project>,
    started: (SystemTime, Instant),
    failure: &Failure,
) {
    let envelope = envelope(
        kind,
        state::new_run_id(kind, started.0),
        project,
        started,
        failure.code,
        Some(failure.reason.clone()),
        serde_json::Value::Null,
    );
    if let Err(e) = contract::write_json_atomic(path, &envelope) {
        eprintln!("dokimasia: cannot write {}: {e}", path.display());
    }
}

fn envelope<R>(
    kind: &str,
    run_id: String,
    project: Option<Project>,
    started: (SystemTime, Instant),
    code: ExitCode,
    reason: Option<String>,
    result: R,
) -> Envelope<R> {
    Envelope {
        schema: contract::schema_id(kind),
        tool_version: TOOL_VERSION.to_string(),
        run_id,
        project: project.unwrap_or(Project {
            root: String::new(),
            id: String::new(),
            config_md5: String::new(),
        }),
        started_at: state::rfc3339_utc(started.0),
        ended_at: state::rfc3339_utc(SystemTime::now()),
        duration_s: started.1.elapsed().as_secs_f64(),
        exit_code: code,
        verdict: verdict(code),
        reason,
        result,
        cleanup: Cleanup::none(),
        warnings: vec![],
    }
}

fn kind(command: &Command) -> &'static str {
    match command {
        Command::Lot(LotCommand::Freeze { .. }) => "lot-freeze",
        Command::Lot(LotCommand::Check { .. }) => "lot-check",
        Command::Gate(_) => gate::KIND,
        Command::Schema { .. } => "schema",
        Command::Doctor => "doctor",
        Command::Help { .. } => "help",
    }
}

pub(crate) fn verdict(code: ExitCode) -> Verdict {
    match code {
        ExitCode::Green => Verdict::Green,
        ExitCode::Red => Verdict::Red,
        ExitCode::Busy => Verdict::Pending,
        _ => Verdict::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_help_fits_in_forty_lines() {
        let lines = AGENT_HELP.lines().count();
        assert!(lines <= 40, "{lines} lines");
    }

    #[test]
    fn agent_help_lists_every_contract_exit_code() {
        for code in [0, 1, 2, 3, 4, 5, 6, 130] {
            assert!(
                AGENT_HELP
                    .lines()
                    .any(|l| l.trim_start().starts_with(&format!("{code} "))),
                "{code}"
            );
        }
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn help_agent_and_lot_freeze_from_diff_parse() {
        let help = Cli::try_parse_from(["dokimasia", "help", "--agent"]).unwrap();
        assert!(matches!(help.command, Command::Help { agent: true }));
        let freeze =
            Cli::try_parse_from(["dokimasia", "lot", "freeze", "a", "--from-diff"]).unwrap();
        assert!(matches!(
            freeze.command,
            Command::Lot(LotCommand::Freeze { from_diff: true, ref files, .. }) if files.is_empty()
        ));
    }

    #[test]
    fn freeze_without_files_or_from_diff_is_a_usage_error() {
        let opened = open_config_from_text("schema = 1");
        let store = lot::Store {
            dir: PathBuf::from("/state/lots"),
            project_id: "p".into(),
        };
        let err = freeze(&opened, &store, Path::new("/path"), "a", &[], false).unwrap_err();
        assert_eq!(err.code, ExitCode::Usage);
    }

    fn open_config_from_text(text: &str) -> Opened {
        let config = config::parse(text.as_bytes()).unwrap();
        Opened {
            root: PathBuf::from("/path/to/project"),
            config,
            project: Project {
                root: String::new(),
                id: "p".into(),
                config_md5: String::new(),
            },
        }
    }

    #[test]
    fn verdict_follows_the_exit_code() {
        assert_eq!(verdict(ExitCode::Green), Verdict::Green);
        assert_eq!(verdict(ExitCode::Integrity), Verdict::Error);
        assert_eq!(verdict(ExitCode::Busy), Verdict::Pending);
    }
}
