use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use clap::{CommandFactory, Parser, Subcommand};
use serde::Serialize;

use crate::admission::Publisher;
use crate::config::{self, Config};
use crate::contract::{
    self, Cleanup, CleanupStatus, Envelope, ExitCode, Failure, Project, TOOL_VERSION, Verdict,
};
use crate::git_source::Source;
use crate::runner::Cancel;
use crate::{
    admission, affected, battery, ci, doctor, gate, gate_memory, hook, lock, lot, mirror, mutate,
    resources, schema, selected_run, state, user_config,
};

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
    /// Run a mutant battery on the project's persistent mirror.
    Mutate(MutateArgs),
    /// Manage the project's persistent mirror.
    #[command(subcommand)]
    Mirror(MirrorCommand),
    /// List the tests reached by changed files.
    Affected(AffectedArgs),
    /// Print the JSON Schema of a command result or of the config file.
    Schema { target: String },
    /// Check the toolchain and prerequisites.
    Doctor,
    /// Read the CI runs of a commit through gh.
    #[command(subcommand)]
    Ci(CiCommand),
    /// Print help; `--agent` prints the short reference meant for coding agents.
    Help {
        #[arg(long)]
        agent: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum MirrorCommand {
    /// List the recorded mirrors.
    List,
    /// Hand the mirror to the scratch provider and forget it.
    Drop {
        /// Release the mirror `mirror list` names, whether its project exists or not.
        #[arg(long, value_name = "ID")]
        id: Option<String>,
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

/// At most one of `--manifest` and `--files`; checked by `mutate_request` so the refusal
/// still writes its `--json` envelope.
#[derive(Debug, clap::Args)]
pub struct MutateArgs {
    /// Commit to mutate; HEAD of the checkout by default.
    #[arg(long)]
    pub base: Option<String>,
    /// Lot frozen with `lot freeze`.
    #[arg(long, value_name = "LOT")]
    pub manifest: Option<String>,
    /// Files of the checkout to overlay, frozen now.
    #[arg(long, num_args = 1.., value_name = "FILE")]
    pub files: Vec<PathBuf>,
    /// JSON array of `{ id, file, anchor, replacement }`.
    #[arg(long, value_name = "FILE")]
    pub mutants: Vec<PathBuf>,
    /// One mutant as `<file>:<anchor>=><replacement>`.
    #[arg(long, value_name = "MUTANT")]
    pub mutant: Vec<String>,
    /// Separator of `--mutant`, when the code holds `=>`.
    #[arg(long, default_value = battery::DEFAULT_SEPARATOR)]
    pub sep: String,
    /// Test files to run against each mutant.
    #[arg(long, num_args = 1.., value_name = "TEST")]
    pub test: Vec<String>,
    /// Wait up to this many seconds for another battery of this project.
    #[arg(long, value_name = "SECONDS")]
    pub wait: Option<u64>,
}

/// Changed files, a lot, or both; checked by `affected::run` so the refusal still writes its
/// `--json` envelope.
#[derive(Debug, clap::Args)]
pub struct AffectedArgs {
    /// Changed files, deleted ones included.
    pub files: Vec<PathBuf>,
    /// Add the files of a lot frozen with `lot freeze`.
    #[arg(long, value_name = "LOT")]
    pub from_lot: Option<String>,
    /// Also select the tests naming this identifier.
    #[arg(long, value_name = "NAME")]
    pub symbol: Vec<String>,
    /// Include the tests that enumerate the tree.
    #[arg(long)]
    pub wide: bool,
    /// Run the selected tests with `[affected].run_argv`.
    #[arg(long)]
    pub run: bool,
}

#[derive(Debug, Subcommand)]
pub enum GateCommand {
    /// Current state or final summary of a run; without one, the running gates of the state
    /// directory and their memory.
    Status { run_id: Option<String> },
}

#[derive(Debug, Subcommand)]
pub enum CiCommand {
    Status {
        /// Commit to read, any revision git resolves; HEAD by default.
        #[arg(long)]
        sha: Option<String>,
        /// Poll until every run completes; meant for a background shell.
        #[arg(long)]
        wait: bool,
        /// Longest wait, in minutes.
        #[arg(long, value_name = "MIN", requires = "wait", default_value_t = 60)]
        timeout: u64,
    },
}

const MIRROR_DROP_KIND: &str = "mirror-drop";
const MIRROR_LIST_KIND: &str = "mirror-list";

/// Milliseconds between two polls of `ci status --wait`, replacing the default.
const CI_POLL_ENV: &str = "DOKIMASIA_CI_POLL_MS";
const CI_POLL: Duration = Duration::from_secs(30);
/// Milliseconds `ci status --wait` polls for a run of the commit to appear, replacing the
/// default.
const CI_GRACE_ENV: &str = "DOKIMASIA_CI_GRACE_MS";
const CI_GRACE: Duration = Duration::from_secs(120);

/// `gate status` without a run.
const HOME_STATUS_KIND: &str = "gate-status";

pub const AGENT_HELP: &str = "\
dokimasia: deterministic verification runs; every command prints at most 20 lines.

Usage
  dokimasia lot freeze <name> <file>... [--from-diff]  freeze md5 + size of a lot
  dokimasia lot check <name>                          compare the lot to its freeze
  dokimasia gate (--manifest <lot> | --files <f>... | --no-lot) [--base <sha>]
                 [--keep] [--wait <s>] [--work <dir>]  run the gate in a disposable clone
  dokimasia gate status [<run_id>]                    running gates and their memory, or one run
  dokimasia mutate (--mutants <f.json> | --mutant '<file>:<anchor>=><new>') --test <./t>...
                   [--sep <s>] [--wait <s>] [--base <sha>] [--manifest <lot> | --files <f>...]
  dokimasia mirror list | mirror drop [--id <id>]     list the mutate mirrors, hand one back
  dokimasia affected <file>... [--from-lot <lot>] [--symbol <s>]... [--wide] [--run]
  dokimasia doctor                                    toolchain, CLI version, gh
  dokimasia ci status [--sha <rev>] [--wait [--timeout <min>]]  CI runs of HEAD via gh
  dokimasia schema <target>                           JSON Schema (config, lot, lot-check, gate, ...)
  dokimasia help --agent                              this reference
  --json <file>   also write the full JSON envelope (atomic write)

Exit codes
  0  green: lot identical, all checks passed
  1  red: failing test or step, surviving mutant
  2  usage or invalid config; unknown lot
  3  environment: toolchain, requires/pin, gh, memory telemetry; mirror left on disk
  4  integrity: lot drift, non-conforming restore
  5  busy: lock held, gate refused (budget, oom) or running, CI still running; affected gate
  6  nothing to read: no CI run
  130 interrupted, children killed by PID

Files
  config     dokimasia.toml, searched from the cwd upward
  user       $DOKIMASIA_HOME/config.toml: machine-local [scratch] create/remove
  state      $DOKIMASIA_HOME, else the local data dir; lots/<project-id>.<name>.json
  results    lot, doctor, mirror write their envelope only where --json points;
             a failed command still writes it, with verdict error and reason
  runs       gate, mutate write runs/<run_id>.verdict.json, .summary.txt, .done;
             ci status, affected write runs/<run_id>.verdict.json; its path ends the output

Rules
  --from-diff reads git status and ls-files, never a worktree diff. check
  reports the changed, missing and reappeared files of a lot.
";

struct Outcome<R> {
    lines: Vec<String>,
    result: R,
    code: ExitCode,
    warnings: Vec<String>,
    cleanup: Cleanup,
    reason: Option<String>,
}

struct Opened {
    root: PathBuf,
    config: Config,
    project: Project,
}

pub fn run(cli: Cli) -> Result<ExitCode, Failure> {
    let started = (SystemTime::now(), Instant::now());
    if let Some(json) = &cli.json {
        gate::refuse_json_in_source(&current_dir()?, json)?;
    }
    let failure_json = cli.json.clone();
    let kind = kind(&cli.command);
    let run_id = state::new_run_id(kind, started.0);
    let mut project = None;
    let mut refused = None;
    Cancel::on_console_interrupt()
        .map_err(|e| Failure::new(ExitCode::Environment, e))
        .and_then(|cancel| execute(cli, started, &run_id, &mut project, &mut refused, &cancel))
        .inspect_err(|failure| {
            if let Some(path) = &failure_json {
                let project = project.clone();
                write_failure(path, kind, &run_id, project, started, failure, refused);
            }
        })
}

/// `project` is set as soon as the config is open, and `refused` when a gate is refused on
/// memory, for the envelope of the failure.
/// A command that finds `cancel` raised at its end exits `Interrupted`.
fn execute(
    cli: Cli,
    started: (SystemTime, Instant),
    run_id: &str,
    project: &mut Option<Project>,
    refused: &mut Option<gate::AdmissionReport>,
    cancel: &Cancel,
) -> Result<ExitCode, Failure> {
    let cwd = current_dir()?;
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
            let found = config::discover(&cwd).ok();
            let opened = found.as_deref().map(open_config).transpose();
            let project = match &opened {
                Ok(o) => Ok(o.as_ref().map(|o| doctor::Project {
                    root: &o.root,
                    config: &o.config,
                })),
                Err(f) => Err(f.reason.as_str()),
            };
            let run_id = state::new_run_id("doctor", started.0);
            let home = state::home();
            if let Ok(home) = &home {
                let root = found.as_deref().and_then(Path::parent).unwrap_or(&cwd);
                state::refuse_home_in_source(home, &[&cwd, root])?;
            }
            let user = match &home {
                Ok(home) => match user_config::load(home) {
                    Ok(Some(loaded)) => doctor::UserSource::Loaded(loaded),
                    Ok(None) => doctor::UserSource::Absent(user_config::path(home)),
                    Err(f) => doctor::UserSource::Invalid(f.reason),
                },
                Err(f) => doctor::UserSource::Unavailable(f.reason.clone()),
            };
            let probe = doctor::SystemProbe {
                logs: home
                    .as_ref()
                    .ok()
                    .map(|home| state::RunFiles::new(&state::runs_dir(home), &run_id)),
                cancel: cancel.clone(),
                env: opened
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|o| doctor::env_policy(&o.config.env))
                    .unwrap_or_default(),
            };
            let mut report = doctor::run(
                project.as_ref().map(Option::as_ref).map_err(|r| *r),
                &user,
                &probe,
            );
            if let Ok(home) = &home {
                let linked = mirror::folder_warning(home);
                doctor::mirror_records(&mut report, mirror::list(home), linked);
                // A user config that does not parse says nothing of the policy to inspect.
                let policy = match &user {
                    doctor::UserSource::Loaded(l) => {
                        Some((l.config.places(), l.config.memory_budget_percent()))
                    }
                    doctor::UserSource::Absent(_) => {
                        let none = user_config::UserConfig::default();
                        Some((none.places(), none.memory_budget_percent()))
                    }
                    _ => None,
                };
                if let Some((places, budget)) = policy {
                    let now = state::unix_ms(SystemTime::now());
                    let inspected =
                        admission::inspect(home, places, budget, &resources::physical_memory, now);
                    let measured = opened.as_ref().ok().and_then(Option::as_ref);
                    let estimate = measured.filter(|_| cfg!(windows)).and_then(|o| {
                        // A plan that cannot be built fails the config checks already.
                        let plan = gate::plan_identity(&o.config, gate::BaselineMode::RerunFailing);
                        let fingerprint = plan.ok()?.fingerprint();
                        let profile = gate_memory::load(home, &o.project.id, &o.root);
                        Some(profile.map(|p| gate_memory::estimate(p.as_ref(), &fingerprint)))
                    });
                    doctor::gate_admission(&mut report, inspected, estimate);
                }
            }
            let code = if cancel.is_cancelled() {
                ExitCode::Interrupted
            } else {
                report.exit_code()
            };
            let outcome = Outcome {
                lines: report.summary(),
                result: report,
                code,
                warnings: vec![],
                cleanup: Cleanup::none(),
                reason: None,
            };
            finish(
                cli.json.as_deref(),
                "doctor",
                run_id,
                opened.ok().flatten().map(|o| o.project),
                started,
                outcome,
                None,
            )
        }
        Command::Gate(args) => {
            match &args.status {
                Some(GateCommand::Status { run_id: Some(run) }) => {
                    return gate::status(run, cli.json.as_deref());
                }
                Some(GateCommand::Status { run_id: None }) => {
                    let (state, lines, code) = gate::home_status()?;
                    let outcome = Outcome {
                        lines,
                        reason: (code == ExitCode::Busy)
                            .then(|| format!("{} gate(s) running", state.active_count)),
                        result: state,
                        code,
                        warnings: vec![],
                        cleanup: Cleanup::none(),
                    };
                    let run_id = run_id.to_string();
                    return finish(
                        cli.json.as_deref(),
                        HOME_STATUS_KIND,
                        run_id,
                        None,
                        started,
                        outcome,
                        None,
                    );
                }
                None => {}
            }
            let request = gate_request(args)?;
            let opened = open_project(&cwd, project)?;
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
                refused,
            )
        }
        Command::Mutate(args) => {
            let request = mutate_request(args)?;
            let opened = open_project(&cwd, project)?;
            mutate::run(
                mutate::Target {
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
        Command::Mirror(MirrorCommand::List) => {
            let home = state::home()?;
            state::refuse_home_in_source(&home, &[&cwd])?;
            let recorded = mirror::list(&home)?;
            let linked = mirror::folder_warning(&home);
            // First, so that the summary cap keeps it.
            let lines = linked
                .iter()
                .map(|w| format!("warning: {w}"))
                .chain(mirror::list_summary(&recorded))
                .collect();
            finish(
                cli.json.as_deref(),
                MIRROR_LIST_KIND,
                run_id.to_string(),
                None,
                started,
                Outcome {
                    lines,
                    code: ExitCode::Green,
                    warnings: linked.into_iter().collect(),
                    cleanup: Cleanup::none(),
                    reason: None,
                    result: recorded,
                },
                None,
            )
        }
        Command::Mirror(MirrorCommand::Drop { id }) => {
            let target = drop_target(&cwd, id.as_deref(), project)?;
            let root = Path::new(&target.project.root);
            // A provider may need a repository to start in; a gone project has none left.
            let start = if !root.is_dir() && !state::protected_dirs(&cwd).is_empty() {
                cwd.as_path()
            } else {
                root
            };
            let provider = user_config::load(&target.home)?
                .and_then(|loaded| loaded.config.scratch)
                .and_then(|scratch| scratch.provider(Some(start)));
            // Before the lock, which creates and removes files in that folder.
            mirror::check_folder(&target.home)?;
            let _lock = lock::acquire(
                &mirror::dir(&target.home),
                &target.project.id,
                "mirror",
                None,
                cancel,
            )?;
            let dropped = mirror::drop_recorded(
                &target.home,
                &target.project.id,
                &target.sources,
                provider.as_ref(),
                cancel,
            )?;
            let code = match dropped.cleanup.status {
                _ if cancel.is_cancelled() => ExitCode::Interrupted,
                CleanupStatus::Left => ExitCode::Environment,
                _ => ExitCode::Green,
            };
            finish(
                cli.json.as_deref(),
                MIRROR_DROP_KIND,
                run_id.to_string(),
                Some(target.project),
                started,
                Outcome {
                    lines: mirror::drop_summary(&dropped),
                    code,
                    warnings: vec![],
                    reason: dropped.cleanup.reason.clone(),
                    cleanup: dropped.cleanup,
                    result: dropped.result,
                },
                None,
            )
        }
        Command::Affected(args) => {
            let request = affected::Request {
                files: args.files,
                from_lot: args.from_lot,
                symbols: args.symbol,
                wide: args.wide,
                run: args.run,
            };
            let opened = open_project(&cwd, project)?;
            let target = affected::Target {
                root: &opened.root,
                config: &opened.config,
                project: &opened.project,
            };
            let mut report = affected::run(&target, &cwd, &request)?;
            if cancel.is_cancelled() {
                return Err(Failure::new(ExitCode::Interrupted, "interrupted"));
            }
            let files = state::RunFiles::new(&state::runs_dir(&state::home()?), run_id);
            let ran = request
                .run
                .then(|| {
                    selected_run::run(&target, &report.result, &files, run_id, started.0, cancel)
                })
                .transpose()?;
            let (code, reason, cleanup) = match ran {
                Some(ran) => {
                    report.result.run = ran.report;
                    // Under the first line, so the cap never hides what the tests said.
                    report.lines.splice(1..1, ran.lines);
                    (ran.code, ran.reason, ran.cleanup)
                }
                None => (ExitCode::Green, None, Cleanup::none()),
            };
            let code = finish(
                cli.json.as_deref(),
                affected::KIND,
                run_id.to_string(),
                Some(opened.project.clone()),
                started,
                Outcome {
                    lines: report.lines,
                    result: report.result,
                    code,
                    warnings: report.warnings,
                    cleanup,
                    reason,
                },
                Some(&files),
            )?;
            if request.run {
                state::mark_done(&files).map_err(|e| {
                    Failure::new(ExitCode::Environment, format!("cannot write .done: {e}"))
                })?;
            }
            Ok(code)
        }
        Command::Ci(CiCommand::Status { sha, wait, timeout }) => {
            // The home is checked before the project is opened: a project that does not
            // open still leaves its error verdict under `runs/`.
            let found = config::discover(&cwd).ok();
            let root = found.as_deref().and_then(Path::parent).unwrap_or(&cwd);
            let home = state::home()?;
            state::refuse_home_in_source(&home, &[&cwd, root])?;
            let files = state::RunFiles::new(&state::runs_dir(&home), run_id);
            open_project(&cwd, project)
                .and_then(|opened| {
                    let ran = ci_status(&opened, sha.as_deref(), wait, timeout, cancel);
                    // A Ctrl-C can end a gh child before the flag is read: the run is
                    // interrupted whatever that child's exit said.
                    if cancel.is_cancelled() {
                        return Err(Failure::new(ExitCode::Interrupted, "interrupted"));
                    }
                    let (outcome, of_checkout_head) = ran?;
                    let code = finish(
                        cli.json.as_deref(),
                        "ci",
                        run_id.to_string(),
                        Some(opened.project.clone()),
                        started,
                        outcome,
                        Some(&files),
                    )?;
                    if of_checkout_head && matches!(code, ExitCode::Green | ExitCode::Red) {
                        hook::forget_pushes(&opened.project.id, &opened.root);
                    }
                    Ok(code)
                })
                .inspect_err(|failure| {
                    let envelope =
                        failure_envelope("ci", run_id, project.clone(), started, failure);
                    match state::write_verdict(&files, &envelope) {
                        Ok(()) => println!(
                            "exit {}   verdict {}",
                            failure.code.code(),
                            files.verdict().display()
                        ),
                        Err(e) => {
                            eprintln!("dokimasia: cannot write {}: {e}", files.verdict().display())
                        }
                    }
                })
        }
        Command::Lot(command) => {
            let opened = open_project(&cwd, project)?;
            let home = state::home()?;
            state::refuse_home_in_source(&home, &[&cwd, &opened.root])?;
            let store = lot::Store {
                dir: home.join("lots"),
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
                        warnings: vec![],
                        cleanup: Cleanup::none(),
                        reason: None,
                    };
                    finish(
                        cli.json.as_deref(),
                        "lot-freeze",
                        state::new_run_id("lot-freeze", started.0),
                        Some(opened.project),
                        started,
                        outcome,
                        None,
                    )
                }
                LotCommand::Check { name } => {
                    let head = Source::open(&opened.root)?.rev_parse("HEAD")?;
                    let result = lot::check(&store, &opened.root, &head, &name)?;
                    let outcome = Outcome {
                        lines: lot::check_summary(&result),
                        code: result.exit_code(),
                        result,
                        warnings: vec![],
                        cleanup: Cleanup::none(),
                        reason: None,
                    };
                    finish(
                        cli.json.as_deref(),
                        "lot-check",
                        state::new_run_id("lot-check", started.0),
                        Some(opened.project),
                        started,
                        outcome,
                        None,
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

fn mutate_request(args: MutateArgs) -> Result<mutate::Request, Failure> {
    let lot = match (args.manifest, args.files.is_empty()) {
        (Some(name), true) => gate::LotRequest::Manifest(name),
        (None, false) => gate::LotRequest::Files(args.files),
        (None, true) => gate::LotRequest::None,
        (Some(_), false) => {
            return Err(Failure::new(
                ExitCode::Usage,
                "mutate: give at most one of --manifest and --files",
            ));
        }
    };
    Ok(mutate::Request {
        base: args.base,
        lot,
        batteries: args.mutants,
        inline: args.mutant,
        separator: args.sep,
        tests: args.test,
        wait: args.wait,
    })
}

fn ci_status(
    opened: &Opened,
    sha: Option<&str>,
    wait: bool,
    timeout: u64,
    cancel: &Cancel,
) -> Result<(Outcome<ci::CiResult>, bool), Failure> {
    let section = opened.config.ci.as_ref().ok_or_else(|| {
        Failure::new(
            ExitCode::Usage,
            format!("ci status: no [ci] section in {}", config::FILE_NAME),
        )
    })?;
    let source = Source::open(&opened.root)?;
    let checkout_head = source.rev_parse("HEAD")?;
    let head = match sha {
        Some(rev) => source.rev_parse(rev)?,
        None => checkout_head.clone(),
    };
    let query = ci::Query {
        is_checkout_head: head == checkout_head,
        head: head.clone(),
        branch: source.branch()?,
        workflows: section.workflows.clone(),
        ignore: section.ignore.clone(),
    };
    let gh = ci::SystemGh {
        cwd: opened.root.clone(),
        cancel: cancel.clone(),
    };
    // The run commit is resolved first: a Usage failure means it is not in the local history.
    let behind = |run_sha: &str| {
        source
            .count_commits(run_sha, &head)
            .map_err(|f| match f.code {
                ExitCode::Usage => format!(
                    "run commit {} is not in the local history",
                    run_sha.get(..7).unwrap_or(run_sha)
                ),
                _ => f.reason,
            })
    };
    let wait = if wait {
        Some(ci::Wait {
            timeout: Duration::from_secs(timeout.saturating_mul(60)),
            interval: wait_ms(CI_POLL_ENV, CI_POLL)?,
            grace: wait_ms(CI_GRACE_ENV, CI_GRACE)?,
        })
    } else {
        None
    };
    let report = ci::status(&query, &gh, &behind, wait.as_ref(), cancel)?;
    let outcome = Outcome {
        lines: ci::summary(&report),
        code: report.code,
        warnings: report.warnings,
        cleanup: Cleanup::none(),
        reason: report.reason.map(str::to_string),
        result: report.result,
    };
    Ok((outcome, query.is_checkout_head))
}

fn wait_ms(key: &str, default: Duration) -> Result<Duration, Failure> {
    let Some(value) = std::env::var_os(key) else {
        return Ok(default);
    };
    match value.to_str().and_then(|ms| ms.parse::<u64>().ok()) {
        Some(ms) if ms > 0 => Ok(Duration::from_millis(ms)),
        _ => Err(Failure::new(
            ExitCode::Usage,
            format!("{key}={value:?}: expected a positive number of milliseconds"),
        )),
    }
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

struct DropTarget {
    home: PathBuf,
    project: Project,
    /// A mirror under one of these, or in its repository, is left alone.
    sources: Vec<PathBuf>,
}

/// Without `id`, the mirror of the project of `cwd`. With it, no project is opened: a record
/// naming no project is refused while something is at its path, since nothing then says which
/// checkout to protect; what is protected is the recorded checkout, when it exists, and the
/// repository of `cwd`.
fn drop_target(
    cwd: &Path,
    id: Option<&str>,
    project: &mut Option<Project>,
) -> Result<DropTarget, Failure> {
    let Some(id) = id else {
        let opened = open_project(cwd, project)?;
        let home = state::home()?;
        state::refuse_home_in_source(&home, &[cwd, &opened.root])?;
        return Ok(DropTarget {
            home,
            project: opened.project,
            sources: vec![opened.root],
        });
    };
    let home = state::home()?;
    state::refuse_home_in_source(&home, &[cwd])?;
    mirror::check_recorded(&home, id)?;
    // An unreadable record is left to `drop_recorded`, which refuses it.
    let record = mirror::record(&home, id);
    // `symlink_metadata`: a dangling link at the path is still something there.
    if let Some(unowned) = record.as_ref().filter(|r| r.project.is_none())
        && !matches!(fs::symlink_metadata(&unowned.path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Err(Failure::new(
            ExitCode::Environment,
            format!(
                "mirror {}: its record names no project, left alone: run `mirror drop` from the \
                 project, or remove the folder by hand",
                unowned.path
            ),
        ));
    }
    let root = record.and_then(|r| r.project);
    let mut sources = state::protected_dirs(cwd);
    if let Some(root) = root.as_deref().map(Path::new).filter(|r| r.is_dir()) {
        state::refuse_home_in_source(&home, &[root])?;
        sources.push(root.to_path_buf());
    }
    let target = Project {
        root: root.unwrap_or_default(),
        id: id.to_string(),
        config_md5: String::new(),
    };
    *project = Some(target.clone());
    Ok(DropTarget {
        home,
        project: target,
        sources,
    })
}

fn current_dir() -> Result<PathBuf, Failure> {
    std::env::current_dir()
        .map_err(|e| Failure::new(ExitCode::Environment, format!("current directory: {e}")))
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
    verdict: Option<&state::RunFiles>,
) -> Result<ExitCode, Failure> {
    let mut envelope = envelope(
        kind,
        run_id,
        project,
        started,
        outcome.code,
        outcome.reason,
        outcome.result,
    );
    envelope.warnings = outcome.warnings;
    envelope.cleanup = outcome.cleanup;
    let write_json = || match json {
        Some(path) => admission::publish_json(path, Publisher::Other, &envelope),
        None => Ok(()),
    };
    let Some(files) = verdict else {
        for line in contract::cap_summary(outcome.lines) {
            println!("{line}");
        }
        write_json()?;
        return Ok(outcome.code);
    };
    // The verdict comes last, so it never says green while the command fails on --json.
    write_json()?;
    state::write_verdict(files, &envelope).map_err(|e| {
        Failure::new(
            ExitCode::Environment,
            format!("{}: {e}", files.verdict().display()),
        )
    })?;
    let last = format!(
        "exit {}   verdict {}",
        outcome.code.code(),
        files.verdict().display()
    );
    // Placed first so that the cap keeps it, then moved to the end.
    let mut lines = contract::cap_summary([vec![last], outcome.lines].concat());
    lines.rotate_left(1);
    for line in lines {
        println!("{line}");
    }
    Ok(outcome.code)
}

/// Replaces whatever sits at `path`, so an earlier result is never read as this one.
fn write_failure(
    path: &Path,
    kind: &str,
    run_id: &str,
    project: Option<Project>,
    started: (SystemTime, Instant),
    failure: &Failure,
    refused: Option<gate::AdmissionReport>,
) {
    let envelope = failure_envelope(kind, run_id, project, started, failure);
    let written = match refused.or_else(|| admission::refusal_report(&failure.reason)) {
        Some(report) => admission::publish_json(
            path,
            Publisher::Other,
            &gate::GateEnvelope {
                envelope,
                progress: None,
                resources: None,
                admission: Some(report),
            },
        ),
        None => admission::publish_json(path, Publisher::Other, &envelope),
    };
    if let Err(refused) = written {
        eprintln!(
            "dokimasia: cannot write {}: {}",
            path.display(),
            refused.reason
        );
    }
}

fn failure_envelope(
    kind: &str,
    run_id: &str,
    project: Option<Project>,
    started: (SystemTime, Instant),
    failure: &Failure,
) -> Envelope<serde_json::Value> {
    envelope(
        kind,
        run_id.to_string(),
        project,
        started,
        failure.code,
        Some(failure.reason.clone()),
        serde_json::Value::Null,
    )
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
        Command::Gate(GateArgs {
            status: Some(GateCommand::Status { run_id: None }),
            ..
        }) => HOME_STATUS_KIND,
        Command::Gate(_) => gate::KIND,
        Command::Mutate(_) => mutate::KIND,
        Command::Mirror(MirrorCommand::Drop { .. }) => MIRROR_DROP_KIND,
        Command::Mirror(MirrorCommand::List) => MIRROR_LIST_KIND,
        Command::Affected(_) => affected::KIND,
        Command::Schema { .. } => "schema",
        Command::Doctor => "doctor",
        Command::Ci(CiCommand::Status { .. }) => "ci",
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
    fn ci_status_timeout_needs_wait_and_defaults_to_an_hour() {
        assert!(Cli::try_parse_from(["dokimasia", "ci", "status", "--timeout", "5"]).is_err());
        let waiting = Cli::try_parse_from(["dokimasia", "ci", "status", "--wait"]).unwrap();
        assert!(matches!(
            waiting.command,
            Command::Ci(CiCommand::Status {
                wait: true,
                timeout: 60,
                sha: None
            })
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
