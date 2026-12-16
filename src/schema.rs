use schemars::{JsonSchema, Schema, schema_for};
use serde_json::{Value, json};

use crate::admission::HomeState;
use crate::affected::AffectedResult;
use crate::ci::CiResult;
use crate::config::Config;
use crate::contract::{Envelope, ExitCode, Failure, schema_id};
use crate::doctor::Report;
use crate::gate::{GateEnvelope, GateResult};
use crate::lot::{LotCheckResult, LotManifest};
use crate::mirror::{DropResult, ListResult};
use crate::mutate::MutateResult;
use crate::user_config::UserConfig;

/// Accepted by `schema_for`.
pub const TARGETS: &[&str] = &[
    "config",
    "user-config",
    "lot",
    "lot-freeze",
    "lot-check",
    "doctor",
    "gate",
    "gate-status",
    "mutate",
    "mirror-drop",
    "mirror-list",
    "affected",
    "ci",
];

/// JSON Schema of a command result (`gate`, `lot-check`, ...), of a lot manifest (`lot`) or of
/// `config`.
pub fn schema_for(target: &str) -> Result<Value, Failure> {
    let schema = match target {
        "config" => with_id(schema_for!(Config), target),
        "user-config" => with_id(schema_for!(UserConfig), target),
        "lot" => pinned(schema_for!(LotManifest), target),
        "lot-freeze" => envelope::<LotManifest>(target),
        "lot-check" => envelope::<LotCheckResult>(target),
        "doctor" => envelope::<Report>(target),
        "gate" => nullable_result(pinned(schema_for!(GateEnvelope<GateResult>), target)),
        "gate-status" => nullable_result(envelope::<HomeState>(target)),
        "ci" => envelope::<CiResult>(target),
        "mutate" => envelope::<MutateResult>(target),
        "mirror-drop" => envelope::<DropResult>(target),
        "mirror-list" => envelope::<ListResult>(target),
        "affected" => envelope::<AffectedResult>(target),
        other => {
            return Err(Failure::new(
                ExitCode::Usage,
                format!("schema {other:?}: expected one of {}", TARGETS.join(", ")),
            ));
        }
    };
    Ok(schema.to_value())
}

fn envelope<R: JsonSchema>(kind: &str) -> Schema {
    pinned(schema_for!(Envelope<R>), kind)
}

fn with_id(mut schema: Schema, kind: &str) -> Schema {
    schema.insert("$id".into(), json!(schema_id(kind)));
    schema
}

/// A refusal and a run still alive have no result, which the Rust type does not say.
fn nullable_result(mut schema: Schema) -> Schema {
    if let Some(result) = schema
        .get_mut("properties")
        .and_then(|properties| properties.get_mut("result"))
    {
        *result = json!({ "anyOf": [result.take(), { "type": "null" }] });
    }
    schema
}

/// The `schema` property is a free string in Rust; the published schema pins its value.
fn pinned(schema: Schema, kind: &str) -> Schema {
    let mut schema = with_id(schema, kind);
    if let Some(Value::Object(props)) = schema.get_mut("properties") {
        props.insert("schema".into(), json!({ "const": schema_id(kind) }));
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_target_yields_an_object_schema_with_its_id() {
        for target in TARGETS {
            let s = schema_for(target).unwrap();
            assert_eq!(s["$id"], schema_id(target), "{target}");
            assert_eq!(s["type"], "object", "{target}");
        }
    }

    #[test]
    fn gate_envelope_pins_its_schema_constant() {
        let s = schema_for("gate").unwrap();
        assert_eq!(s["properties"]["schema"]["const"], "dokimasia.gate/1");
        let required: Vec<&str> = s["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for field in [
            "schema",
            "run_id",
            "project",
            "exit_code",
            "verdict",
            "result",
            "cleanup",
        ] {
            assert!(required.contains(&field), "{field}");
        }
    }

    #[test]
    fn gate_progress_is_an_optional_field_beside_an_unchanged_result() {
        let s = schema_for("gate").unwrap();
        assert_eq!(
            s["properties"]["result"],
            json!({ "anyOf": [{ "$ref": "#/$defs/GateResult" }, { "type": "null" }] })
        );
        assert!(s["properties"]["progress"].is_object());
        let required = s["required"].as_array().unwrap();
        assert!(!required.contains(&json!("progress")), "{required:?}");
        let running = &s["$defs"]["GateRunning"]["properties"];
        for field in ["steps", "current", "budget_left_s"] {
            assert!(running[field].is_object(), "{field}");
        }
    }

    #[test]
    fn step_groups_add_only_optional_fields() {
        let gate = schema_for("gate").unwrap();
        for (definition, field) in [("Step", "parallel_group"), ("GateRunning", "current_steps")] {
            let definition = &gate["$defs"][definition];
            assert!(definition["properties"][field].is_object(), "{field}");
            let required = definition["required"].as_array().unwrap();
            assert!(!required.contains(&json!(field)), "{required:?}");
        }
        let config = schema_for("config").unwrap();
        let step = &config["$defs"]["Step"];
        assert!(step["properties"]["parallel_group"].is_object(), "{step}");
        let required = step["required"].as_array().unwrap();
        assert!(!required.contains(&json!("parallel_group")), "{required:?}");
    }

    #[test]
    fn gate_admission_is_optional_and_lists_its_refusals() {
        let s = schema_for("gate").unwrap();
        assert!(s["properties"]["admission"].is_object());
        let required = s["required"].as_array().unwrap();
        assert!(!required.contains(&json!("admission")), "{required:?}");
        let codes = s["$defs"]["RefusalCode"].to_string();
        for code in [
            "repository",
            "capacity",
            "work",
            "output",
            "older-build",
            "admission",
            "budget",
            "oom",
        ] {
            assert!(codes.contains(&format!("\"{code}\"")), "{code}: {codes}");
        }
        assert!(s["$defs"]["MemoryCheck"]["properties"]["budget_check"].is_object());
    }

    #[test]
    fn exit_code_schema_lists_the_contract_codes() {
        let s = schema_for("lot-check").unwrap();
        let exit = &s["$defs"]["ExitCode"]["enum"];
        assert_eq!(exit, &json!([0, 1, 2, 3, 4, 5, 6, 130]));
    }

    #[test]
    fn scratch_belongs_to_the_user_config_schema_only() {
        let project = schema_for("config").unwrap();
        assert_eq!(project["additionalProperties"], false);
        assert!(project["properties"].get("scratch").is_none());
        let user = schema_for("user-config").unwrap();
        assert_eq!(user["$id"], "dokimasia.user-config/1");
        assert_eq!(user["additionalProperties"], false);
        assert!(user["properties"]["scratch"].is_object());
    }

    #[test]
    fn unknown_target_is_a_usage_error() {
        assert_eq!(schema_for("nope").unwrap_err().code, ExitCode::Usage);
    }
}
