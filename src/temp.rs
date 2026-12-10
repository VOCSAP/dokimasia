use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::contract::{Cleanup, CleanupStatus, ExitCode, Failure};
use crate::runner::{self, Cancel, EnvPolicy, Outcome as RunOutcome, Output, Run, Spec};

/// External tool that owns disposable folders. `create` prints the new folder path on stdout;
/// `remove` receives the folder path as its last argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchProvider {
    pub create: Vec<OsString>,
    pub remove: Vec<OsString>,
}

/// A disposable work directory. Removal goes through the provider only, never through a
/// recursive delete of our own: without a provider the folder is kept and reported `left`.
/// Dropping an unfinished `WorkDir`, including during a panic, still attempts the removal.
#[derive(Debug)]
pub struct WorkDir {
    path: PathBuf,
    provider: Option<Provider>,
    finished: bool,
}

/// A provider with the environment and time limit its commands run under.
#[derive(Debug, Clone)]
struct Provider {
    commands: ScratchProvider,
    env: EnvPolicy,
    timeout: Duration,
}

impl WorkDir {
    /// Provider commands run through the shared runner under `env`, each bounded by `timeout`.
    pub fn create(
        provider: Option<&ScratchProvider>,
        fallback_root: &Path,
        env: &EnvPolicy,
        timeout: Duration,
    ) -> Result<WorkDir, Failure> {
        let provider = provider.map(|commands| Provider {
            commands: commands.clone(),
            env: env.clone(),
            timeout,
        });
        let path = match &provider {
            Some(provider) => provider_create(provider)?,
            None => fallback_create(fallback_root)?,
        };
        let work = WorkDir {
            path,
            provider,
            finished: false,
        };
        fs::create_dir(work.tmp_dir()).map_err(|e| {
            Failure::new(
                ExitCode::Environment,
                format!("cannot create {}: {e}", work.tmp_dir().display()),
            )
        })?;
        Ok(work)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.path.join("tmp")
    }

    /// TEMP, TMP and TMPDIR for children, so the files they create stay inside the work dir.
    pub fn child_env(&self) -> Vec<(OsString, OsString)> {
        let tmp = self.tmp_dir().into_os_string();
        ["TEMP", "TMP", "TMPDIR"]
            .into_iter()
            .map(|key| (OsString::from(key), tmp.clone()))
            .collect()
    }

    pub fn finish(mut self) -> Cleanup {
        self.finished = true;
        self.release()
    }

    fn release(&self) -> Cleanup {
        match &self.provider {
            Some(provider) => provider_remove(provider, &self.path),
            None => Cleanup {
                work_dir: Some(display(&self.path)),
                status: CleanupStatus::Left,
                reason: Some(
                    "no scratch provider configured: the work directory is kept".to_string(),
                ),
                operator_command: None,
            },
        }
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let _ = self.release();
        }
    }
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Provider output is a path or an error line; anything longer is truncated.
const PROVIDER_OUTPUT_LIMIT: usize = 64 * 1024;

/// Runs a provider command; `Err` carries why it did not exit 0.
fn invoke(provider: &Provider, argv: &[OsString], extra: Option<&Path>) -> Result<Run, String> {
    let mut argv = argv.to_vec();
    argv.extend(extra.map(|path| path.as_os_str().to_os_string()));
    let spec = Spec {
        argv,
        cwd: std::env::temp_dir(),
        env: provider.env.clone(),
        timeout: Some(provider.timeout),
        output: Output::Capture {
            limit: PROVIDER_OUTPUT_LIMIT,
        },
    };
    let run = runner::run(&spec, &Cancel::new());
    match &run.outcome {
        RunOutcome::Exited { code: 0 } => Ok(run),
        RunOutcome::Exited { code } => Err(format!("exit {code}: {}", first_line(&run.stderr))),
        RunOutcome::TimedOut => Err(format!("timed out after {:?}", provider.timeout)),
        RunOutcome::Interrupted => Err("interrupted".to_string()),
        RunOutcome::SpawnFailed { reason } => Err(reason.clone()),
    }
}

fn provider_create(provider: &Provider) -> Result<PathBuf, Failure> {
    let refused = |reason: String| {
        Failure::new(
            ExitCode::Environment,
            format!("scratch provider create: {reason}"),
        )
    };
    let run = invoke(provider, &provider.commands.create, None).map_err(refused)?;
    let path = PathBuf::from(first_line(&run.stdout));
    if !path.is_dir() {
        return Err(refused(format!(
            "printed {:?}, which is not a directory",
            path.display()
        )));
    }
    Ok(path)
}

fn provider_remove(provider: &Provider, path: &Path) -> Cleanup {
    let left = |reason: String| Cleanup {
        work_dir: Some(display(path)),
        status: CleanupStatus::Left,
        reason: Some(reason),
        operator_command: Some(operator_command(&provider.commands.remove, path)),
    };
    match invoke(provider, &provider.commands.remove, Some(path)) {
        Err(reason) => left(format!("scratch provider remove: {reason}")),
        Ok(_) if path.exists() => {
            left("scratch provider remove: the directory is still there".to_string())
        }
        Ok(_) => Cleanup {
            work_dir: Some(display(path)),
            status: CleanupStatus::Removed,
            reason: None,
            operator_command: None,
        },
    }
}

fn operator_command(remove: &[OsString], path: &Path) -> String {
    remove
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .chain(std::iter::once(display(path)))
        .map(|arg| {
            if arg.contains(' ') {
                format!("\"{arg}\"")
            } else {
                arg
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fallback_create(root: &Path) -> Result<PathBuf, Failure> {
    let failed = |e: std::io::Error| {
        Failure::new(
            ExitCode::Environment,
            format!(
                "cannot create a work directory under {}: {e}",
                root.display()
            ),
        )
    };
    fs::create_dir_all(root).map_err(failed)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = root.join(format!("work-{}-{nanos:x}", std::process::id()));
    fs::create_dir(&path).map_err(failed)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_command_appends_the_quoted_path() {
        let remove = vec![OsString::from("scratch"), OsString::from("rm")];
        assert_eq!(
            operator_command(&remove, Path::new("/path/to/work dir")),
            "scratch rm \"/path/to/work dir\""
        );
    }

    #[test]
    fn first_line_skips_blank_lines() {
        assert_eq!(first_line(b"\n  \nrefused: busy\nmore"), "refused: busy");
    }
}
