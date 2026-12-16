use std::ffi::OsString;
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{argv, usage};
use crate::contract::{ExitCode, Failure};
use crate::temp::ScratchProvider;

/// Machine-local settings, under the state directory and never in a repository.
pub const FILE_NAME: &str = "config.toml";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    /// Commands that create and remove disposable directories on this machine.
    pub scratch: Option<Scratch>,
    /// Machine-local limits for mutation runs.
    pub mutate: Option<Mutate>,
    /// What this state directory admits.
    pub gate: Option<GateLimits>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mutate {
    /// Explicit mutant command cap in MiB. The baseline is never capped.
    #[schemars(range(min = 1))]
    pub memory_cap_mib: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateLimits {
    /// Gates that may run at once, each on a repository of its own. 1 when absent.
    pub max_parallel: Option<NonZeroU32>,
    /// Share of the physical memory the learned peaks of the running gates may add up to.
    /// Absent, no gate is refused for memory.
    #[schemars(range(min = 1, max = 100))]
    pub memory_budget_percent: Option<u8>,
}

impl UserConfig {
    /// How many gates may run at once.
    pub fn places(&self) -> NonZeroU32 {
        self.gate
            .as_ref()
            .and_then(|gate| gate.max_parallel)
            .unwrap_or(NonZeroU32::MIN)
    }

    pub fn memory_budget_percent(&self) -> Option<u8> {
        self.gate
            .as_ref()
            .and_then(|gate| gate.memory_budget_percent)
    }
}

/// Both or neither. `create` prints the absolute path of a new empty directory on stdout;
/// `remove` receives that path as its last argument.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Scratch {
    pub create: Option<Vec<String>>,
    pub remove: Option<Vec<String>>,
    /// Absolute folder the provider allocates under. It is created when missing and replaces
    /// `{root}` in `create` and `remove`; `{root}` is refused without it.
    pub root: Option<String>,
}

const ROOT_PLACEHOLDER: &str = "{root}";

impl Scratch {
    /// `Some` only when both commands are set, which validation guarantees for a loaded file.
    pub fn commands(&self) -> Option<(&[String], &[String])> {
        match (&self.create, &self.remove) {
            (Some(c), Some(r)) => Some((c, r)),
            _ => None,
        }
    }

    /// The provider, its commands starting in `project_root` when that folder exists.
    pub fn provider(&self, project_root: Option<&Path>) -> Option<ScratchProvider> {
        let fill = |argv: &[String]| -> Vec<OsString> {
            argv.iter()
                .map(|arg| match &self.root {
                    Some(root) => arg.replace(ROOT_PLACEHOLDER, root).into(),
                    None => arg.into(),
                })
                .collect()
        };
        self.commands().map(|(create, remove)| ScratchProvider {
            create: fill(create),
            remove: fill(remove),
            root: self.root.as_ref().map(PathBuf::from),
            cwd: project_root.map(Path::to_path_buf),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub path: PathBuf,
    pub config: UserConfig,
}

pub fn path(home: &Path) -> PathBuf {
    home.join(FILE_NAME)
}

/// `None` when the file does not exist: every setting in it is optional.
pub fn load(home: &Path) -> Result<Option<Loaded>, Failure> {
    let path = path(home);
    match fs::read(&path) {
        Ok(bytes) => parse(&bytes)
            .map(|config| {
                Some(Loaded {
                    path: path.clone(),
                    config,
                })
            })
            .map_err(|f| Failure::new(f.code, format!("{}: {}", path.display(), f.reason))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Failure::new(
            ExitCode::Environment,
            format!("{}: {e}", path.display()),
        )),
    }
}

pub fn parse(bytes: &[u8]) -> Result<UserConfig, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|_| usage("not UTF-8"))?;
    let config: UserConfig = toml::from_str(text).map_err(|e| usage(e.to_string().trim_end()))?;
    if let Some(s) = &config.scratch {
        validate_scratch(s)?;
    }
    if config
        .mutate
        .as_ref()
        .is_some_and(|mutate| mutate.memory_cap_mib == Some(0))
    {
        return Err(usage("mutate.memory_cap_mib must be greater than zero"));
    }
    if config
        .memory_budget_percent()
        .is_some_and(|percent| !(1..=100).contains(&percent))
    {
        return Err(usage("gate.memory_budget_percent must be from 1 to 100"));
    }
    Ok(config)
}

fn validate_scratch(s: &Scratch) -> Result<(), Failure> {
    if let Some(root) = &s.root
        && !Path::new(root).is_absolute()
    {
        return Err(usage("scratch.root must be an absolute path"));
    }
    match (&s.create, &s.remove) {
        (None, None) if s.root.is_some() => Err(usage("scratch.root needs both create and remove")),
        (None, None) => Ok(()),
        (Some(create), Some(remove)) => {
            argv("scratch.create", create)?;
            argv("scratch.remove", remove)?;
            if remove.iter().any(|a| a.contains("{dir}")) {
                return Err(usage(
                    "scratch.remove: drop {dir}, the directory is appended as the last argument",
                ));
            }
            let uses_root = |argv: &[String]| argv.iter().any(|a| a.contains(ROOT_PLACEHOLDER));
            if s.root.is_none() && (uses_root(create) || uses_root(remove)) {
                return Err(usage(
                    "scratch: {root} is used in create or remove but scratch.root is not set",
                ));
            }
            Ok(())
        }
        _ => Err(usage("scratch: set both create and remove, or neither")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDER: &str =
        "[scratch]\ncreate = [\"scratch-tool\", \"new\"]\nremove = [\"scratch-tool\", \"drop\"]";

    fn reason(text: &str) -> String {
        let failure = parse(text.as_bytes()).unwrap_err();
        assert_eq!(failure.code, ExitCode::Usage, "{}", failure.reason);
        failure.reason
    }

    #[test]
    fn provider_with_both_commands_parses() {
        let c = parse(PROVIDER.as_bytes()).unwrap();
        let provider = c.scratch.as_ref().unwrap().provider(None).unwrap();
        assert_eq!(provider.create, ["scratch-tool", "new"]);
        assert_eq!(provider.remove, ["scratch-tool", "drop"]);
        assert_eq!((provider.root, provider.cwd), (None, None));
    }

    fn with_root(create: &str, remove: &str) -> String {
        let root = std::env::temp_dir();
        format!(
            "[scratch]\nroot = '{}'\ncreate = [{create}]\nremove = [{remove}]",
            root.display()
        )
    }

    #[test]
    fn root_replaces_its_placeholder_in_both_commands() {
        let text = with_root(
            "'t', 'new', '--in', '{root}'",
            "'t', 'drop', '--under={root}/x'",
        );
        let c = parse(text.as_bytes()).unwrap();
        let root = std::env::temp_dir();
        let project = root.join("project");
        let provider = c.scratch.unwrap().provider(Some(&project)).unwrap();
        let shown = root.display().to_string();
        assert_eq!(provider.create[3], shown.as_str());
        assert_eq!(provider.remove[2], format!("--under={shown}/x").as_str());
        assert_eq!(provider.root, Some(root));
        assert_eq!(provider.cwd, Some(project));
    }

    #[test]
    fn root_placeholder_without_a_root_is_a_usage_error() {
        for (create, remove) in [("{root}", "x"), ("x", "{root}")] {
            let text = format!("[scratch]\ncreate = ['{create}']\nremove = ['{remove}']");
            assert!(reason(&text).contains("{root}"), "{text}");
        }
    }

    #[test]
    fn a_relative_root_or_a_root_without_a_provider_is_refused() {
        let relative = "[scratch]\nroot = 'work/scratch'\ncreate = ['t']\nremove = ['t']";
        assert!(reason(relative).contains("absolute"));
        let alone = format!("[scratch]\nroot = '{}'", std::env::temp_dir().display());
        assert!(reason(&alone).contains("both create and remove"));
    }

    #[test]
    fn empty_file_and_empty_section_have_no_provider() {
        assert_eq!(parse(b"").unwrap(), UserConfig::default());
        let c = parse(b"[scratch]").unwrap();
        assert_eq!(c.scratch.as_ref().and_then(Scratch::commands), None);
    }

    #[test]
    fn one_command_alone_is_refused() {
        assert!(reason("[scratch]\ncreate = [\"t\"]").contains("both"));
        assert!(reason("[scratch]\nremove = [\"t\"]").contains("both"));
    }

    #[test]
    fn dir_placeholder_in_remove_is_refused() {
        let text = "[scratch]\ncreate = [\"t\", \"new\"]\nremove = [\"t\", \"drop\", \"{dir}\"]";
        assert!(reason(text).contains("last argument"));
    }

    #[test]
    fn empty_argv_is_refused() {
        assert!(reason("[scratch]\ncreate = []\nremove = [\"t\"]").contains("scratch.create"));
    }

    #[test]
    fn unknown_key_is_refused() {
        assert!(reason("[gate]\ntimeout_min = 3").contains("unknown field"));
    }

    #[test]
    fn zero_mutant_memory_cap_is_refused() {
        assert_eq!(
            reason("[mutate]\nmemory_cap_mib = 0"),
            "mutate.memory_cap_mib must be greater than zero"
        );
    }

    #[test]
    fn a_gate_has_one_place_unless_the_file_says_otherwise() {
        assert_eq!(parse(b"").unwrap().places().get(), 1);
        assert_eq!(parse(b"[gate]").unwrap().places().get(), 1);
        let three = parse(b"[gate]\nmax_parallel = 3").unwrap();
        assert_eq!(three.places().get(), 3);
        assert!(reason("[gate]\nmax_parallel = 0").contains("nonzero"));
        assert!(reason("[gate]\nmax_paralel = 2").contains("unknown field"));
    }

    #[test]
    fn the_memory_budget_is_off_unless_set_to_a_whole_percentage() {
        let budget = |text: &str| parse(text.as_bytes()).unwrap().memory_budget_percent();
        assert_eq!(budget(""), None);
        assert_eq!(budget("[gate]\nmax_parallel = 2"), None);
        assert_eq!(budget("[gate]\nmemory_budget_percent = 1"), Some(1));
        assert_eq!(budget("[gate]\nmemory_budget_percent = 100"), Some(100));
        for value in ["0", "101"] {
            let text = format!("[gate]\nmemory_budget_percent = {value}");
            assert_eq!(
                reason(&text),
                "gate.memory_budget_percent must be from 1 to 100"
            );
        }
        for value in ["-1", "256", "50.5", "\"50\""] {
            reason(&format!("[gate]\nmemory_budget_percent = {value}"));
        }
    }

    #[test]
    fn load_reads_the_file_under_home_or_reports_none() {
        let home = std::env::temp_dir().join(format!("dokimasia-user-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let absent = load(&home);
        fs::write(path(&home), PROVIDER).unwrap();
        let present = load(&home);
        fs::write(path(&home), "[scratch]\ncreate = [\"t\"]").unwrap();
        let invalid = load(&home);
        fs::remove_file(path(&home)).unwrap();
        fs::remove_dir(&home).unwrap();
        assert_eq!(absent.unwrap(), None);
        assert_eq!(present.unwrap().unwrap().path, path(&home));
        let failure = invalid.unwrap_err();
        assert_eq!(failure.code, ExitCode::Usage);
        assert!(failure.reason.contains(FILE_NAME));
    }
}
