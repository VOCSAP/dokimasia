use std::ffi::OsString;
use std::fs;
use std::io;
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
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mutate {
    /// Explicit mutant command cap in MiB. The baseline is never capped.
    #[schemars(range(min = 1))]
    pub memory_cap_mib: Option<u64>,
}

/// Both or neither. `create` prints the absolute path of a new empty directory on stdout;
/// `remove` receives that path as its last argument.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Scratch {
    pub create: Option<Vec<String>>,
    pub remove: Option<Vec<String>>,
}

impl Scratch {
    /// `Some` only when both commands are set, which validation guarantees for a loaded file.
    pub fn commands(&self) -> Option<(&[String], &[String])> {
        match (&self.create, &self.remove) {
            (Some(c), Some(r)) => Some((c, r)),
            _ => None,
        }
    }

    pub fn provider(&self) -> Option<ScratchProvider> {
        self.commands().map(|(create, remove)| ScratchProvider {
            create: create.iter().map(OsString::from).collect(),
            remove: remove.iter().map(OsString::from).collect(),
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
    Ok(config)
}

fn validate_scratch(s: &Scratch) -> Result<(), Failure> {
    match (&s.create, &s.remove) {
        (None, None) => Ok(()),
        (Some(create), Some(remove)) => {
            argv("scratch.create", create)?;
            argv("scratch.remove", remove)?;
            if remove.iter().any(|a| a.contains("{dir}")) {
                return Err(usage(
                    "scratch.remove: drop {dir}, the directory is appended as the last argument",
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
        let provider = c.scratch.as_ref().and_then(Scratch::provider).unwrap();
        assert_eq!(provider.create, ["scratch-tool", "new"]);
        assert_eq!(provider.remove, ["scratch-tool", "drop"]);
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
