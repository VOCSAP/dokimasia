use crate::contract::Failure;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub checks: Vec<Check>,
}

pub fn run() -> Result<Report, Failure> {
    Err(Failure::not_implemented("doctor"))
}
