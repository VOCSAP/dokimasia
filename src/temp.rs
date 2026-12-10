use std::path::PathBuf;

use crate::contract::{Cleanup, CleanupStatus, Failure};

/// A disposable work directory; removed only through the tool that created it, never recursively.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkDir {
    pub path: PathBuf,
}

pub fn create() -> Result<WorkDir, Failure> {
    Err(Failure::not_implemented("work directory creation"))
}

/// Never fails: a refused removal becomes `CleanupStatus::Left` with the operator command.
pub fn remove(work: WorkDir) -> Cleanup {
    Cleanup {
        work_dir: Some(work.path.to_string_lossy().into_owned()),
        status: CleanupStatus::Left,
        reason: Some("work directory removal: not implemented yet".into()),
        operator_command: None,
    }
}
