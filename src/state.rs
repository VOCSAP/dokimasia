use std::path::PathBuf;

use crate::contract::Failure;

pub const HOME_ENV: &str = "DOKIMASIA_HOME";

/// `DOKIMASIA_HOME`, else the platform local data directory; flat files only.
pub fn home() -> Result<PathBuf, Failure> {
    Err(Failure::not_implemented("state home"))
}

/// `<UTC yyyymmddThhmmss>-<kind>-<4 hex>`.
pub fn new_run_id(_kind: &str) -> Result<String, Failure> {
    Err(Failure::not_implemented("run id"))
}
