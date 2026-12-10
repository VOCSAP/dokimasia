use std::path::{Path, PathBuf};

use crate::contract::Failure;

pub const FILE_NAME: &str = "dokimasia.toml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub schema: u32,
    pub requires: Option<String>,
    pub pin: Option<String>,
}

/// First `dokimasia.toml` found walking up from `start`.
pub fn discover(_start: &Path) -> Result<PathBuf, Failure> {
    Err(Failure::not_implemented("config discovery"))
}

pub fn load(_path: &Path) -> Result<Config, Failure> {
    Err(Failure::not_implemented("config loading"))
}
