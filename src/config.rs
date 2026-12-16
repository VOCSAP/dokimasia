use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use md5::{Digest, Md5};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::contract::{ExitCode, Failure};
use crate::glob::Globs;
use crate::state::{self, LogKind};

pub const FILE_NAME: &str = "dokimasia.toml";
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Format version of this file.
    pub schema: u32,
    /// Compatible CLI versions, as a semver requirement (`">=0.1, <0.2"`).
    pub requires: Option<String>,
    /// Exact CLI version this project was qualified with.
    pub pin: Option<String>,
    /// Checked before any run.
    #[serde(default)]
    pub toolchain: Vec<Toolchain>,
    /// Environment of every child process.
    #[serde(default)]
    pub env: EnvSection,
    pub workspace: Option<Workspace>,
    pub gate: Option<Gate>,
    pub mirror: Option<Mirror>,
    pub mutate: Option<Mutate>,
    pub affected: Option<Affected>,
    pub ci: Option<Ci>,
    pub hooks: Option<Hooks>,
}

/// A config without a gate step stays valid for the other commands; `gate` refuses it, since
/// it would verify nothing and still read as green.
pub const NO_GATE_STEP: &str = "[gate].steps lists no step, so a gate would verify nothing: \
                                add at least one { name = \"...\", argv = [\"...\"] } to it";

impl Config {
    pub fn has_gate_step(&self) -> bool {
        self.gate.iter().any(|g| !g.steps.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Toolchain {
    pub name: String,
    pub probe: Vec<String>,
    /// File of the project whose trimmed content must equal the probe output.
    pub equals_file: Option<String>,
    /// Regular expression the probe output must match.
    pub matches: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnvSection {
    #[serde(default)]
    pub purge_prefixes: Vec<String>,
    #[serde(default)]
    pub purge_exact: Vec<String>,
    #[serde(default)]
    pub set: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Install {
    pub name: String,
    pub argv: Vec<String>,
    #[serde(default = "dot")]
    pub cwd: String,
}

fn dot() -> String {
    ".".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    #[serde(default)]
    pub install: Vec<Install>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub timeout_min: Option<u32>,
    #[serde(default)]
    pub carry_git_paths: Vec<String>,
    #[serde(default)]
    pub rerun_argv: Vec<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub name: String,
    pub argv: Vec<String>,
    #[serde(default = "dot")]
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub report: Report,
    pub logs: Option<String>,
    #[serde(default)]
    pub rerun_on_base: bool,
    /// Consecutive gate steps with the same value form one group.
    pub parallel_group: Option<String>,
}

/// How a step's result is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Report {
    #[default]
    ExitCode,
    CiReplayJson,
    BunLog,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mirror {
    #[serde(default)]
    pub stamp_files: Vec<String>,
    /// Directories reused between runs, only while their content manifest is unchanged.
    #[serde(default)]
    pub reuse_dirs: Vec<String>,
    #[serde(default)]
    pub install: Vec<Install>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mutate {
    pub test_argv: Vec<String>,
    /// Regular expression every `--test` argument must match.
    pub test_arg_pattern: String,
    pub timeout_s: Option<u32>,
    #[serde(default)]
    pub weak_kill_patterns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Affected {
    #[serde(default)]
    pub tests: Vec<String>,
    #[serde(default)]
    pub helpers: Vec<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub tsconfig: Vec<String>,
    #[serde(default)]
    pub text_read_calls: Vec<String>,
    #[serde(default)]
    pub wide_readers: Vec<String>,
    #[serde(default)]
    pub run_argv: Vec<String>,
    /// Longest `--run`, in seconds; 600 by default.
    pub timeout_s: Option<u32>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

/// Exactly one of `add` and `verdict`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub when: Vec<String>,
    pub add: Option<Vec<String>>,
    pub verdict: Option<RuleVerdict>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RuleVerdict {
    Gate,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Ci {
    pub provider: CiProvider,
    #[serde(default)]
    pub workflows: Vec<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CiProvider {
    Github,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    #[serde(default)]
    pub push_reminder: bool,
    #[serde(default)]
    pub redirect: Vec<Redirect>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Redirect {
    /// Regular expression matched against the Bash command.
    #[serde(rename = "match")]
    pub pattern: String,
    pub message: String,
}

pub fn discover(start: &Path) -> Result<PathBuf, Failure> {
    start
        .ancestors()
        .map(|dir| dir.join(FILE_NAME))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            Failure::new(
                ExitCode::Usage,
                format!("no {FILE_NAME} in {} or any parent", start.display()),
            )
        })
}

pub fn load(path: &Path) -> Result<Config, Failure> {
    let bytes = fs::read(path).map_err(|e| usage(format!("{}: {e}", path.display())))?;
    parse(&bytes).map_err(|f| usage(format!("{}: {}", path.display(), f.reason)))
}

pub fn parse(bytes: &[u8]) -> Result<Config, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|_| usage("not UTF-8"))?;
    let config: Config = toml::from_str(text).map_err(|e| {
        let declares_scratch =
            toml::from_str::<toml::Table>(text).is_ok_and(|table| table.contains_key("scratch"));
        if declares_scratch {
            usage(format!(
                "[scratch] is a property of the machine: move it to the user config \
                 <DOKIMASIA_HOME>/{}",
                crate::user_config::FILE_NAME
            ))
        } else {
            usage(e.to_string().trim_end())
        }
    })?;
    validate(&config)?;
    Ok(config)
}

pub(crate) fn usage(reason: impl Into<String>) -> Failure {
    Failure::new(ExitCode::Usage, reason)
}

fn validate(c: &Config) -> Result<(), Failure> {
    if c.schema != SCHEMA_VERSION {
        return Err(usage(format!(
            "schema = {} is not supported (expected {SCHEMA_VERSION})",
            c.schema
        )));
    }
    if let Some(req) = &c.requires {
        semver::VersionReq::parse(req).map_err(|e| usage(format!("requires = {req:?}: {e}")))?;
    }
    if let Some(pin) = &c.pin {
        semver::Version::parse(pin).map_err(|e| usage(format!("pin = {pin:?}: {e}")))?;
    }
    let step_env = c
        .gate
        .iter()
        .flat_map(|g| &g.steps)
        .flat_map(|s| s.env.keys());
    if let Some(key) = c
        .env
        .set
        .keys()
        .chain(step_env)
        .find(|key| crate::runner::reserved(key))
    {
        return Err(usage(format!(
            "env {key}: GIT_* and DOKIMASIA_* variables cannot be set by the project"
        )));
    }
    if c.env.purge_prefixes.iter().any(String::is_empty) {
        return Err(usage(
            "env.purge_prefixes: an empty prefix would purge every variable",
        ));
    }
    names("toolchain", c.toolchain.iter().map(|t| t.name.as_str()))?;
    if let Some(w) = &c.workspace {
        names(
            "workspace.install",
            w.install.iter().map(|i| i.name.as_str()),
        )?;
    }
    if let Some(m) = &c.mirror {
        names("mirror.install", m.install.iter().map(|i| i.name.as_str()))?;
    }
    if let Some(g) = &c.gate {
        names("gate.steps", g.steps.iter().map(|s| s.name.as_str()))?;
        groups(&g.steps)?;
    }
    let toolchain = c
        .toolchain
        .iter()
        .map(|t| ("toolchain", LogKind::Toolchain, t.name.as_str()));
    let workspace = c.workspace.iter().flat_map(|w| &w.install);
    let steps = c.gate.iter().flat_map(|g| &g.steps);
    logs(
        "gate",
        toolchain
            .clone()
            .chain(workspace.map(|i| ("workspace.install", LogKind::Install, i.name.as_str())))
            .chain(steps.map(|s| ("gate.steps", LogKind::Step, s.name.as_str()))),
    )?;
    let mirror = c.mirror.iter().flat_map(|m| &m.install);
    logs(
        "mutate",
        toolchain.chain(mirror.map(|i| ("mirror.install", LogKind::Install, i.name.as_str()))),
    )?;
    for t in &c.toolchain {
        let key = format!("toolchain {:?}", t.name);
        argv(&key, &t.probe)?;
        match (&t.equals_file, &t.matches) {
            (Some(_), None) => {}
            (None, Some(re)) => regex(&key, re)?,
            _ => {
                return Err(usage(format!(
                    "{key}: set exactly one of equals_file and matches"
                )));
            }
        }
    }
    let installs = c.workspace.iter().flat_map(|w| &w.install);
    for i in installs.chain(c.mirror.iter().flat_map(|m| &m.install)) {
        argv(&format!("install {:?}", i.name), &i.argv)?;
    }
    if let Some(g) = &c.gate {
        for s in &g.steps {
            argv(&format!("gate step {:?}", s.name), &s.argv)?;
        }
    }
    if let Some(m) = &c.mutate {
        argv("mutate.test_argv", &m.test_argv)?;
        regex("mutate.test_arg_pattern", &m.test_arg_pattern)?;
        for p in &m.weak_kill_patterns {
            regex("mutate.weak_kill_patterns", p)?;
        }
    }
    if let Some(a) = &c.affected {
        let globs = |key: &str, patterns: &[String]| Globs::new(key, patterns).map(drop);
        globs("affected.tests", &a.tests)?;
        globs("affected.helpers", &a.helpers)?;
        globs("affected.sources", &a.sources)?;
        globs("affected.exclude", &a.exclude)?;
        globs("affected.wide_readers", &a.wide_readers)?;
        for r in &a.rules {
            globs("affected.rules.when", &r.when)?;
            globs("affected.rules.add", r.add.as_deref().unwrap_or_default())?;
            if r.add.is_some() == r.verdict.is_some() {
                return Err(usage(format!(
                    "affected rule {:?}: set exactly one of add and verdict",
                    r.when
                )));
            }
        }
    }
    if let Some(h) = &c.hooks {
        for r in &h.redirect {
            regex("hooks.redirect.match", &r.pattern)?;
        }
    }
    Ok(())
}

pub(crate) fn argv(key: &str, argv: &[String]) -> Result<(), Failure> {
    match argv.first() {
        Some(program) if !program.is_empty() => Ok(()),
        _ => Err(usage(format!("{key}: argv must start with a program"))),
    }
}

/// Names are display text; files written for them use a derived id, so only an empty
/// name, a control character or a repeat within one section is refused.
fn names<'a>(section: &str, names: impl Iterator<Item = &'a str>) -> Result<(), Failure> {
    let mut seen = std::collections::HashSet::new();
    for name in names {
        if name.trim().is_empty() {
            return Err(usage(format!("{section}: empty name")));
        }
        if name.chars().any(char::is_control) {
            return Err(usage(format!(
                "{section} {name:?}: name holds a control character"
            )));
        }
        if !seen.insert(name) {
            return Err(usage(format!("{section} {name:?}: name used twice")));
        }
    }
    Ok(())
}

/// A group is one unbroken run of steps: a name met again further down is refused rather than
/// merged at a distance.
fn groups(steps: &[Step]) -> Result<(), Failure> {
    let mut seen = std::collections::HashSet::new();
    let mut previous = None;
    for step in steps {
        let group = step.parallel_group.as_deref();
        if let Some(name) = group {
            let refused = |why: &str| {
                Err(usage(format!(
                    "gate.steps {:?}: parallel_group {name:?} {why}",
                    step.name
                )))
            };
            if name.trim().is_empty() {
                return refused("is empty");
            }
            if name.chars().any(char::is_control) {
                return refused("holds a control character");
            }
            if group != previous && !seen.insert(name) {
                return refused("resumes after other steps, list the steps of a group together");
            }
        }
        previous = group;
    }
    Ok(())
}

/// `logs` lists every named section one run consumes: two distinct names can still derive the
/// same log file id, and that run would then write both logs to one file.
fn logs<'a>(
    run: &str,
    logs: impl Iterator<Item = (&'a str, LogKind, &'a str)>,
) -> Result<(), Failure> {
    let mut seen = std::collections::HashMap::new();
    for (section, kind, name) in logs {
        let id = state::file_id(kind, name);
        if let Some((other_section, other)) = seen.insert(id.clone(), (section, name)) {
            return Err(usage(format!(
                "{other_section} {other:?} and {section} {name:?}: same log file id {id} \
                 in a {run} run, rename one"
            )));
        }
    }
    Ok(())
}

fn regex(key: &str, pattern: &str) -> Result<(), Failure> {
    regex::Regex::new(pattern).map(|_| ()).map_err(|e| {
        usage(format!(
            "{key}: invalid regular expression {pattern:?}: {e}"
        ))
    })
}

/// `requires` and `pin` against the running CLI; a mismatch is an environment precondition.
pub fn check_version(c: &Config, tool_version: &str) -> Result<(), Failure> {
    let env = |reason: String| Failure::new(ExitCode::Environment, reason);
    let version = semver::Version::parse(tool_version)
        .map_err(|e| env(format!("CLI version {tool_version:?}: {e}")))?;
    if let Some(req) = &c.requires {
        let parsed = semver::VersionReq::parse(req)
            .map_err(|e| usage(format!("requires = {req:?}: {e}")))?;
        if !parsed.matches(&version) {
            return Err(env(format!(
                "CLI {tool_version} does not satisfy requires = {req:?}"
            )));
        }
    }
    if let Some(pin) = &c.pin
        && pin != tool_version
    {
        return Err(env(format!("CLI {tool_version} is not pin = {pin:?}")));
    }
    Ok(())
}

/// Stable key of a project in the state directory: `<root dir name>-<8 hex of its path>`.
pub fn project_id(root: &Path) -> String {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let name: String = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let digest = Md5::digest(root.to_string_lossy().as_bytes());
    let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{name}-{hex}")
}

/// Whether `id` has the shape `project_id` gives, which holds no path separator.
pub fn is_project_id(id: &str) -> bool {
    id.rsplit_once('-').is_some_and(|(name, hex)| {
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && hex.len() == 8
            && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub fn md5_hex(bytes: &[u8]) -> String {
    Md5::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
schema = 1
requires = ">=0.1, <0.2"
pin = "0.1.0"
toolchain = [
  { name = "bun", probe = ["bun", "--version"], equals_file = ".bun-version" },
  { name = "node", probe = ["node", "--version"], matches = "^v24\\." },
]

[env]
purge_prefixes = ["SECRET_"]
purge_exact = ["MSYS_NO_PATHCONV"]
set = { CI = "true" }

[workspace]
install = [{ name = "deps", argv = ["bun", "install"], cwd = "." }]

[gate]
timeout_min = 30
carry_git_paths = ["weights.json"]
rerun_argv = ["bun", "test", "{files}"]
steps = [
  { name = "replay", argv = ["bun", "scripts/replay.ts"], cwd = ".", env = { REPLAY_TMP = "{work}/r" }, report = "ci-replay-json", logs = "{work}/r/logs" },
  { name = "typecheck", argv = ["npm", "run", "typecheck"], cwd = "app", report = "exit-code", rerun_on_base = true },
]

[mirror]
stamp_files = ["bun.lock"]
reuse_dirs = ["node_modules"]
install = [{ name = "deps", argv = ["bun", "install"] }]

[mutate]
test_argv = ["bun", "test"]
test_arg_pattern = "^\\./tests/[^/]+\\.test\\.ts$"
timeout_s = 300
weak_kill_patterns = ["Cannot find module", "Export named .* not found"]

[affected]
tests = ["tests/*.test.ts"]
run_argv = ["bun", "test", "{files}"]
rules = [
  { when = ["bun.lock"], verdict = "gate" },
  { when = ["server.ts"], add = ["tests/*server*.test.ts"] },
]

[ci]
provider = "github"
workflows = ["build"]
ignore = ["release"]

[hooks]
push_reminder = true
redirect = [{ match = "\\breplay\\.ts\\b", message = "Use the gate." }]
"#;

    fn with(extra: &str) -> String {
        format!("schema = 1\n{extra}")
    }

    fn reason(text: &str) -> String {
        let failure = parse(text.as_bytes()).unwrap_err();
        assert_eq!(failure.code, ExitCode::Usage, "{}", failure.reason);
        failure.reason
    }

    #[test]
    fn full_example_parses() {
        let c = parse(FULL.as_bytes()).unwrap();
        assert_eq!(c.toolchain.len(), 2);
        assert_eq!(c.gate.unwrap().steps[0].report, Report::CiReplayJson);
        assert_eq!(c.hooks.unwrap().redirect[0].pattern, "\\breplay\\.ts\\b");
        assert_eq!(c.env.set["CI"], "true");
    }

    #[test]
    fn minimal_config_has_empty_sections() {
        let c = parse(b"schema = 1").unwrap();
        assert!(c.toolchain.is_empty() && c.gate.is_none());
    }

    #[test]
    fn unknown_key_is_refused() {
        assert!(reason(&with("[gate]\ntimeout = 3")).contains("unknown field"));
    }

    #[test]
    fn unsupported_schema_is_refused() {
        assert!(reason("schema = 2").contains("schema = 2"));
    }

    #[test]
    fn empty_argv_is_refused() {
        let text = with("[mutate]\ntest_argv = []\ntest_arg_pattern = \"x\"");
        assert!(reason(&text).contains("mutate.test_argv"));
    }

    #[test]
    fn invalid_regex_is_refused() {
        let text = with("[hooks]\nredirect = [{ match = \"(\", message = \"m\" }]");
        assert!(reason(&text).contains("invalid regular expression"));
    }

    #[test]
    fn toolchain_needs_exactly_one_check() {
        let both = with(
            "toolchain = [{ name = \"b\", probe = [\"b\"], equals_file = \"f\", matches = \"x\" }]",
        );
        let neither = with("toolchain = [{ name = \"b\", probe = [\"b\"] }]");
        assert!(reason(&both).contains("exactly one"));
        assert!(reason(&neither).contains("exactly one"));
    }

    #[test]
    fn rule_needs_exactly_one_of_add_and_verdict() {
        let text = with("[affected]\nrules = [{ when = [\"a\"] }]");
        assert!(reason(&text).contains("exactly one of add and verdict"));
    }

    #[test]
    fn scratch_section_is_refused_and_points_to_the_user_config() {
        let text = with(
            "[scratch]\ncreate = [\"scratch-tool\", \"new\"]\nremove = [\"scratch-tool\", \"drop\"]",
        );
        let reason = reason(&text);
        assert!(reason.contains("user config"), "{reason}");
        assert!(reason.contains("<DOKIMASIA_HOME>/config.toml"), "{reason}");
    }

    #[test]
    fn malformed_requires_and_pin_are_usage_errors() {
        assert!(reason(&with("requires = \"not a range\"")).contains("requires"));
        assert!(reason(&with("pin = \"1.x\"")).contains("pin"));
    }

    #[test]
    fn version_mismatch_is_an_environment_precondition() {
        let c = parse(with("requires = \">=0.1, <0.2\"\npin = \"0.1.0\"").as_bytes()).unwrap();
        assert!(check_version(&c, "0.1.0").is_ok());
        let pinned = check_version(&c, "0.1.1").unwrap_err();
        assert_eq!(pinned.code, ExitCode::Environment);
        assert!(pinned.reason.contains("pin"));
        let ranged = check_version(&c, "0.2.0").unwrap_err();
        assert_eq!(ranged.code, ExitCode::Environment);
        assert!(ranged.reason.contains("requires"));
    }

    #[test]
    fn discover_walks_up_to_the_nearest_config() {
        let root = std::env::temp_dir().join(format!("dokimasia-cfg-{}", std::process::id()));
        let nested = root.join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        fs::write(root.join(FILE_NAME), "schema = 1").unwrap();
        let found = discover(&nested);
        fs::remove_file(root.join(FILE_NAME)).unwrap();
        let missing = discover(&nested).unwrap_err();
        for dir in [&nested, &root.join("a"), &root] {
            fs::remove_dir(dir).unwrap();
        }
        assert_eq!(found.unwrap(), root.join(FILE_NAME));
        assert_eq!(missing.code, ExitCode::Usage);
    }

    #[test]
    fn project_id_is_stable_and_file_name_safe() {
        let id = project_id(Path::new("/path/to/my project"));
        assert_eq!(id, project_id(Path::new("/path/to/my project")));
        assert!(id.starts_with("my_project-"));
        assert_ne!(id, project_id(Path::new("/other/my project")));
    }

    #[test]
    fn project_id_follows_the_canonical_root() {
        let root = std::env::temp_dir().join(format!("dokimasia-pid-{}", std::process::id()));
        fs::create_dir_all(root.join("sub")).unwrap();
        let direct = project_id(&root);
        let detour = project_id(&root.join("sub").join(".."));
        fs::remove_dir(root.join("sub")).unwrap();
        fs::remove_dir(&root).unwrap();
        assert_eq!(direct, detour);
    }

    #[test]
    fn names_are_free_display_text_but_not_empty_controlled_or_repeated() {
        let tool = "[[toolchain]]\nname = \"root deps\"\nprobe = [\"t\"]\nmatches = \"x\"";
        assert!(parse(with(tool).as_bytes()).is_ok());
        let step = "[gate]\nsteps = [{ name = \"typecheck desktop\", argv = [\"t\"] }]";
        assert!(parse(with(step).as_bytes()).is_ok());
        let install = "[[workspace.install]]\nname = \"\"\nargv = [\"t\"]";
        assert!(reason(&with(install)).contains("install"));
        let control = "[gate]\nsteps = [{ name = \"a\\tb\", argv = [\"t\"] }]";
        assert!(reason(&with(control)).contains("control"));
        let twice =
            "[gate]\nsteps = [{ name = \"x\", argv = [\"t\"] }, { name = \"x\", argv = [\"u\"] }]";
        assert!(reason(&with(twice)).contains("twice"));
    }

    /// Two distinct names with the same slug and the same 24-bit digest, found by varying the
    /// letter case of one word.
    fn colliding_names() -> (String, String) {
        let word = "abcdefghijklmnop";
        let mut seen = std::collections::HashMap::new();
        for mask in 0u32..1 << word.len() {
            let name: String = word
                .chars()
                .enumerate()
                .map(|(i, c)| {
                    if mask >> i & 1 == 1 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect();
            let digest = Md5::digest(name.as_bytes());
            if let Some(other) = seen.insert([digest[0], digest[1], digest[2]], name.clone()) {
                return (other, name);
            }
        }
        panic!("no two case variants of {word} share a digest prefix")
    }

    #[test]
    fn names_whose_log_files_collide_within_one_run_are_refused() {
        let (a, b) = colliding_names();
        let steps = format!(
            "[gate]\nsteps = [{{ name = {a:?}, argv = [\"t\"] }}, {{ name = {b:?}, argv = [\"u\"] }}]"
        );
        assert!(reason(&with(&steps)).contains("log file"));
        let installs = format!(
            "[mirror]\ninstall = [{{ name = {a:?}, argv = [\"t\"] }}, {{ name = {b:?}, argv = [\"u\"] }}]"
        );
        assert!(reason(&with(&installs)).contains("log file"));
    }

    #[test]
    fn one_name_in_several_sections_of_a_run_is_accepted() {
        let text = with(
            "toolchain = [{ name = \"build\", probe = [\"t\"], matches = \"x\" }]\n\
             [workspace]\ninstall = [{ name = \"build\", argv = [\"t\"] }]\n\
             [gate]\nsteps = [{ name = \"build\", argv = [\"t\"] }]",
        );
        assert!(parse(text.as_bytes()).is_ok());
    }

    /// Gate steps named `s0`, `s1`, ... in the groups given, `None` for a step of its own.
    fn grouped(groups: &[Option<&str>]) -> String {
        let steps: String = groups
            .iter()
            .enumerate()
            .map(|(i, group)| {
                let group = group.map_or(String::new(), |g| format!("parallel_group = {g:?}\n"));
                format!("[[gate.steps]]\nname = \"s{i}\"\nargv = [\"t\"]\n{group}")
            })
            .collect();
        with(&steps)
    }

    #[test]
    fn a_group_of_consecutive_steps_is_accepted_and_a_singleton_too() {
        let groups = [
            None,
            Some("checks"),
            Some("checks"),
            Some("lone"),
            Some("builds"),
            Some("builds"),
            None,
        ];
        let c = parse(grouped(&groups).as_bytes()).unwrap();
        let read: Vec<Option<String>> = c
            .gate
            .unwrap()
            .steps
            .into_iter()
            .map(|s| s.parallel_group)
            .collect();
        assert_eq!(read, groups.map(|g| g.map(str::to_string)));
    }

    #[test]
    fn a_blank_or_controlled_group_name_is_refused() {
        for name in ["", "  "] {
            let reason = reason(&grouped(&[Some(name)]));
            assert!(reason.contains("is empty"), "{reason}");
        }
        let reason = reason(&grouped(&[Some("a\tb")]));
        assert!(reason.contains("control character"), "{reason}");
    }

    #[test]
    fn a_group_name_resuming_after_other_steps_is_refused() {
        for between in [None, Some("other")] {
            let reason = reason(&grouped(&[Some("g"), between, Some("g")]));
            assert!(reason.contains("\"s2\""), "{reason}");
            assert!(reason.contains("resumes"), "{reason}");
        }
    }

    #[test]
    fn an_install_step_cannot_join_a_group() {
        let text =
            with("[[workspace.install]]\nname = \"i\"\nargv = [\"t\"]\nparallel_group = \"g\"");
        let reason = reason(&text);
        assert!(
            reason.contains("unknown field `parallel_group`"),
            "{reason}"
        );
    }

    #[test]
    fn reserved_variables_cannot_be_set_by_the_config() {
        assert!(reason(&with("[env]\nset = { GIT_X = \"1\" }")).contains("GIT_X"));
        let step =
            "[gate]\nsteps = [{ name = \"s\", argv = [\"t\"], env = { DOKIMASIA_HOME = \"x\" } }]";
        assert!(reason(&with(step)).contains("DOKIMASIA_HOME"));
    }

    #[test]
    fn empty_purge_prefix_is_refused() {
        let text = with("[env]\npurge_prefixes = [\"NODE_\", \"\"]");
        assert!(reason(&text).contains("purge_prefixes"));
    }
}
