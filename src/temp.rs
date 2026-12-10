use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::contract::{Cleanup, CleanupStatus, ExitCode, Failure};
use crate::runner;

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
    provider: Option<ScratchProvider>,
    finished: bool,
}

impl WorkDir {
    pub fn create(
        provider: Option<&ScratchProvider>,
        fallback_root: &Path,
    ) -> Result<WorkDir, Failure> {
        let path = match provider {
            Some(provider) => provider_create(provider)?,
            None => fallback_create(fallback_root)?,
        };
        let work = WorkDir {
            path,
            provider: provider.cloned(),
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

fn invoke(argv: &[OsString], extra: Option<&Path>) -> Result<Output, String> {
    let (program, args) = argv.split_first().ok_or("empty provider argv")?;
    let resolved = runner::resolve_program(
        program,
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("PATHEXT").as_deref(),
    )
    .ok_or_else(|| format!("provider program not found: {}", program.to_string_lossy()))?;
    let mut command = Command::new(resolved);
    command.args(args).stdin(Stdio::null());
    if let Some(path) = extra {
        command.arg(path);
    }
    command
        .output()
        .map_err(|e| format!("provider failed to start: {e}"))
}

fn provider_create(provider: &ScratchProvider) -> Result<PathBuf, Failure> {
    let refused = |reason: String| {
        Failure::new(
            ExitCode::Environment,
            format!("scratch provider create: {reason}"),
        )
    };
    let output = invoke(&provider.create, None).map_err(refused)?;
    if !output.status.success() {
        return Err(refused(format!(
            "exit {:?}: {}",
            output.status.code(),
            first_line(&output.stderr)
        )));
    }
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if !path.is_dir() {
        return Err(refused(format!(
            "printed {:?}, which is not a directory",
            path.display()
        )));
    }
    Ok(path)
}

fn provider_remove(provider: &ScratchProvider, path: &Path) -> Cleanup {
    let left = |reason: String| Cleanup {
        work_dir: Some(display(path)),
        status: CleanupStatus::Left,
        reason: Some(reason),
        operator_command: Some(operator_command(&provider.remove, path)),
    };
    match invoke(&provider.remove, Some(path)) {
        Err(reason) => left(reason),
        Ok(output) if output.status.success() && !path.exists() => Cleanup {
            work_dir: Some(display(path)),
            status: CleanupStatus::Removed,
            reason: None,
            operator_command: None,
        },
        Ok(output) => left(format!(
            "scratch provider remove exit {:?}: {}",
            output.status.code(),
            first_line(&output.stderr)
        )),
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
