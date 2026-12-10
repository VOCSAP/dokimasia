use std::path::PathBuf;

use crate::contract::Failure;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LotFile {
    pub path: PathBuf,
    pub md5: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lot {
    pub name: String,
    pub files: Vec<LotFile>,
}

pub fn freeze(_name: &str, _files: &[PathBuf]) -> Result<Lot, Failure> {
    Err(Failure::not_implemented("lot freeze"))
}

/// Fails with `ExitCode::Integrity` when a frozen file drifted.
pub fn check(_name: &str) -> Result<Lot, Failure> {
    Err(Failure::not_implemented("lot check"))
}
