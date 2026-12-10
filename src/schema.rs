use crate::contract::Failure;

/// JSON Schema of a command result (`gate`, `lot`, ...) or of `config`.
pub fn schema_for(_target: &str) -> Result<serde_json::Value, Failure> {
    Err(Failure::not_implemented("schema"))
}
