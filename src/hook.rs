//! `dokimasia hook <event>`: the two Claude Code command hooks. They only add context: they
//! answer no decision, and any failure is an exit 0 with nothing printed.

use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::{self, Ci, Config};
use crate::contract::{self, TOOL_VERSION};
use crate::git_source::Source;
use crate::lock::{self, Lock};
use crate::runner::Cancel;
use crate::shell::{self, Command, Word};
use crate::state;
use crate::temp;

/// Bounds the whole call, a git child included: the confinement of the runner kills it when
/// this process ends.
const DEADLINE: Duration = Duration::from_secs(5);
const LOCK_WAIT_S: u64 = 2;
const REMEMBERED_CALLS: usize = 50;

#[derive(Debug, Clone, Copy)]
enum Event {
    PreToolUse,
    PostToolUse,
}

impl Event {
    fn parse(name: &str) -> Option<Event> {
        match name {
            "PreToolUse" => Some(Event::PreToolUse),
            "PostToolUse" => Some(Event::PostToolUse),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Event::PreToolUse => "PreToolUse",
            Event::PostToolUse => "PostToolUse",
        }
    }
}

#[derive(Deserialize)]
struct Payload {
    cwd: PathBuf,
    tool_name: String,
    tool_use_id: String,
    tool_input: ToolInput,
    #[serde(default)]
    tool_response: Value,
}

#[derive(Deserialize)]
struct ToolInput {
    command: String,
    #[serde(default)]
    run_in_background: bool,
}

pub fn serve(args: &[OsString]) {
    std::panic::set_hook(Box::new(|_| {}));
    let event = match args {
        [only] => only.to_str().and_then(Event::parse),
        _ => None,
    };
    let Some(event) = event else { return };
    let (sender, receiver) = mpsc::channel();
    // A refused thread drops the sender, which ends the wait below at once.
    thread::Builder::new()
        .spawn(move || {
            let mut input = Vec::new();
            if std::io::stdin().read_to_end(&mut input).is_ok() {
                sender.send(answer(event, &input)).ok();
            }
        })
        .ok();
    if let Ok(Some(context)) = receiver.recv_timeout(DEADLINE) {
        let output = json!({
            "hookSpecificOutput": {
                "hookEventName": event.name(),
                "additionalContext": context,
            }
        });
        writeln!(std::io::stdout(), "{output}").ok();
    }
}

fn answer(event: Event, input: &[u8]) -> Option<String> {
    let payload: Payload = serde_json::from_slice(input).ok()?;
    if payload.tool_name != "Bash" || !payload.cwd.is_absolute() {
        return None;
    }
    match event {
        Event::PreToolUse => redirect(&payload),
        Event::PostToolUse => push_reminder(&payload),
    }
}

/// The messages of the `[hooks].redirect` rules the command matches. The config is the one of
/// the repository a lone `git -C` names, else the one found from the cwd.
fn redirect(payload: &Payload) -> Option<String> {
    let line = &payload.tool_input.command;
    let commands = shell::chain(line);
    let target = match commands.as_deref() {
        Some([only]) if runs_git(only) => match step(only) {
            Step::Unclear => return None,
            Step::Git { dirs, .. } if !dirs.is_empty() => Some(resolve(&payload.cwd, &dirs)?),
            _ => None,
        },
        _ => None,
    };
    let file = match target {
        Some(target) => enclosing_config(&target)?,
        None => config::discover(&payload.cwd).ok()?,
    };
    let rules = load(&file)?.hooks?.redirect;
    let messages: Vec<String> = rules
        .into_iter()
        .filter(|rule| Regex::new(&rule.pattern).is_ok_and(|pattern| pattern.is_match(line)))
        .map(|rule| rule.message)
        .collect();
    if messages.is_empty() {
        return None;
    }
    let (_lock, dir) = locked_state(&[&payload.cwd, file.parent()?])?;
    claim(&dir, Event::PreToolUse, &payload.tool_use_id)?;
    Some(messages.join("\n"))
}

fn push_reminder(payload: &Payload) -> Option<String> {
    // A background command has no outcome yet when the hook runs.
    let response = payload.tool_response.as_object()?;
    if payload.tool_input.run_in_background
        || response.get("interrupted") == Some(&Value::Bool(true))
        || response.contains_key("backgroundTaskId")
    {
        return None;
    }
    let commands = shell::chain(&payload.tool_input.command)?;
    let (dirs, pushes) = pushes(&commands)?;
    // In a chain the output mixes what every command prints, so it says nothing about the push.
    let up_to_date = commands.len() == 1
        && ["stdout", "stderr"]
            .iter()
            .filter_map(|stream| response.get(*stream)?.as_str())
            .any(|text| text.contains("Everything up-to-date"));
    if up_to_date {
        return None;
    }
    let file = client_config(&resolve(&payload.cwd, &dirs)?)?;
    let config = load(&file)?;
    if !config.hooks?.push_reminder {
        return None;
    }
    let watched = watched(&config.ci?)?;
    let root = file.parent()?;
    let (_lock, dir) = locked_state(&[&payload.cwd, root])?;
    claim(&dir, Event::PostToolUse, &payload.tool_use_id)?;
    let counter = counter(&dir, &config::project_id(root));
    let total = read_json::<usize>(&counter)
        .unwrap_or(0)
        .saturating_add(pushes);
    contract::write_json_atomic(&counter, &total).ok()?;
    Some(format!(
        "git push succeeded in {}. CI workflows watched there: {watched}. \
         `dokimasia ci status --wait`, run from that directory in the background, reads their \
         verdict. Pushes since the last CI read: {total}.",
        root.display()
    ))
}

/// `None` when `ignore` covers every listed workflow.
fn watched(ci: &Ci) -> Option<String> {
    if ci.workflows.is_empty() {
        return Some(match ci.ignore.is_empty() {
            true => "all".to_string(),
            false => format!("all except {}", ci.ignore.join(", ")),
        });
    }
    let kept: Vec<&str> = ci
        .workflows
        .iter()
        .filter(|name| !ci.ignore.contains(name))
        .map(String::as_str)
        .collect();
    (!kept.is_empty()).then(|| kept.join(", "))
}

/// What one simple command means for the repository a push goes to.
enum Step<'a> {
    Other,
    /// It may act on, or move to, another repository than the one the words name.
    Unclear,
    Git {
        dirs: Vec<&'a str>,
        subcommand: &'a str,
        args: &'a [Word],
    },
}

fn step(command: &Command) -> Step<'_> {
    let start = command
        .iter()
        .position(|word| !is_assignment(&word.text))
        .unwrap_or(command.len());
    let (assignments, words) = command.split_at(start);
    if assignments.iter().any(moves_repository) {
        return Step::Unclear;
    }
    let Some((name, rest)) = words.split_first() else {
        return Step::Other;
    };
    if name.opaque {
        return Step::Unclear;
    }
    match name.text.as_str() {
        "cd" | "pushd" | "popd" | "source" | "." | "eval" | "builtin" | "command" => Step::Unclear,
        "export" | "declare" | "typeset" if rest.iter().any(moves_repository) => Step::Unclear,
        name if is_git(name) => git(rest),
        _ => Step::Other,
    }
}

fn is_git(name: &str) -> bool {
    matches!(name, "git" | "git.exe")
}

fn runs_git(command: &Command) -> bool {
    command
        .iter()
        .find(|word| !is_assignment(&word.text))
        .is_some_and(|word| is_git(&word.text))
}

fn git(words: &[Word]) -> Step<'_> {
    let mut dirs = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.text.as_str() {
            "-C" => match words.next() {
                Some(dir) if !dir.opaque => dirs.push(dir.text.as_str()),
                _ => return Step::Unclear,
            },
            "-c" => {
                let key = words.next().and_then(|pair| pair.text.split('=').next());
                if key.is_none_or(|key| {
                    key.eq_ignore_ascii_case("core.worktree")
                        || key.eq_ignore_ascii_case("core.bare")
                }) {
                    return Step::Unclear;
                }
            }
            "--no-pager"
            | "-P"
            | "-p"
            | "--paginate"
            | "--no-optional-locks"
            | "--literal-pathspecs" => {}
            option if option.starts_with('-') => return Step::Unclear,
            _ if word.opaque => return Step::Unclear,
            subcommand => {
                return Step::Git {
                    dirs,
                    subcommand,
                    args: words.as_slice(),
                };
            }
        }
    }
    Step::Other
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn moves_repository(word: &Word) -> bool {
    let name = word.text.split(['=', '+']).next().unwrap_or_default();
    matches!(
        name,
        "GIT_DIR" | "GIT_WORK_TREE" | "GIT_COMMON_DIR" | "GIT_NAMESPACE"
    ) || name.starts_with("GIT_CONFIG")
}

fn pushes(commands: &[Command]) -> Option<(Vec<&str>, usize)> {
    let mut target: Option<Vec<&str>> = None;
    let mut count = 0;
    for command in commands {
        match step(command) {
            Step::Unclear => return None,
            Step::Git {
                dirs,
                subcommand: "push",
                args,
            } if !args.iter().any(|arg| rehearses(&arg.text)) => {
                // What the push itself sends is never taken from a heredoc.
                if command.iter().any(|word| word.heredoc)
                    || target.as_ref().is_some_and(|known| *known != dirs)
                {
                    return None;
                }
                target = Some(dirs);
                count += 1;
            }
            _ => {}
        }
    }
    Some((target?, count))
}

fn rehearses(arg: &str) -> bool {
    match arg.strip_prefix('-') {
        Some(long) if long.starts_with('-') => matches!(arg, "--dry-run" | "--help"),
        // `-o` takes the rest of the cluster as its value.
        Some(short) => short
            .split('o')
            .next()
            .is_some_and(|flags| flags.contains(['n', 'h'])),
        None => false,
    }
}

fn resolve(cwd: &Path, dirs: &[&str]) -> Option<PathBuf> {
    dirs.iter()
        .filter(|dir| !dir.is_empty())
        .try_fold(cwd.to_path_buf(), |at, dir| Some(at.join(native(dir)?)))
}

/// Git Bash hands `git.exe` the drive path of `/c/x`; its other rooted paths name its own
/// mounts, which this process cannot map.
#[cfg(windows)]
fn native(dir: &str) -> Option<PathBuf> {
    match dir.strip_prefix('/') {
        Some(rest) if !rest.starts_with('/') => {
            let (drive, below) = rest.split_once('/').unwrap_or((rest, ""));
            let mut letters = drive.chars();
            match (letters.next(), letters.next()) {
                (Some(letter), None) if letter.is_ascii_alphabetic() => {
                    Some(PathBuf::from(format!("{letter}:/{below}")))
                }
                _ => None,
            }
        }
        _ => Some(PathBuf::from(dir)),
    }
}

#[cfg(not(windows))]
fn native(dir: &str) -> Option<PathBuf> {
    Some(PathBuf::from(dir))
}

/// The config of the repository `target` is in: the nearest one from `target` up to the
/// repository root, never above it.
fn client_config(target: &Path) -> Option<PathBuf> {
    let top = Source::open(target).ok()?.root().to_path_buf();
    let below = target
        .canonicalize()
        .ok()?
        .strip_prefix(top.canonicalize().ok()?)
        .ok()?
        .to_path_buf();
    below
        .ancestors()
        .map(|dir| top.join(dir).join(config::FILE_NAME))
        .find(|file| file.is_file())
}

/// The same bounded search without running git: a redirect is looked up before every command,
/// and a repository root is a directory that holds `.git`.
fn enclosing_config(target: &Path) -> Option<PathBuf> {
    for dir in target.canonicalize().ok()?.ancestors() {
        let file = dir.join(config::FILE_NAME);
        if file.is_file() {
            return Some(file);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

fn load(file: &Path) -> Option<Config> {
    let config = config::load(file).ok()?;
    config::check_version(&config, TOOL_VERSION).ok()?;
    Some(config)
}

/// Whether `path` lies in the repository holding one of `dirs`, links followed. The repository
/// is found by its `.git` marker: the answer does not depend on git being able to run.
pub(crate) fn inside_repository_of(path: &Path, dirs: &[&Path]) -> bool {
    let target = temp::resolved(path);
    dirs.iter().any(|dir| {
        temp::resolved(dir)
            .ancestors()
            .find(|above| above.join(".git").exists())
            .is_some_and(|root| target.starts_with(root))
    })
}

/// `None`, with nothing created, when the state directory lies in a repository of `clients`.
fn locked_state(clients: &[&Path]) -> Option<(Lock, PathBuf)> {
    let dir = state::home().ok()?.join("hooks");
    if inside_repository_of(&dir, clients) {
        return None;
    }
    let lock = lock::acquire(
        &dir,
        "hooks",
        "hook state",
        Some(LOCK_WAIT_S),
        &Cancel::new(),
    )
    .ok()?;
    Some((lock, dir))
}

/// `None` when this event of this tool call was already answered. The two events of one call
/// share its id.
fn claim(dir: &Path, event: Event, tool_use_id: &str) -> Option<()> {
    let file = dir.join("seen.json");
    let mut seen: Vec<String> = read_json(&file).unwrap_or_default();
    let key = format!("{} {tool_use_id}", event.name());
    if seen.contains(&key) {
        return None;
    }
    seen.push(key);
    let excess = seen.len().saturating_sub(REMEMBERED_CALLS);
    seen.drain(..excess);
    contract::write_json_atomic(&file, &seen).ok()
}

fn counter(dir: &Path, project_id: &str) -> PathBuf {
    dir.join(format!("{project_id}.pushes.json"))
}

fn read_json<T: DeserializeOwned>(file: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

pub(crate) fn forget_pushes(project_id: &str, client: &Path) {
    let Some((_lock, dir)) = locked_state(&[client]) else {
        return;
    };
    let counter = counter(&dir, project_id);
    if counter.exists() {
        contract::write_json_atomic(&counter, &0).ok();
    }
}
