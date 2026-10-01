use anyhow::{Result, anyhow};
use serde_json::Value;

pub fn validate(schema: &Value, value: &Value) -> Result<()> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| anyhow!("Invalid tool schema: {error}"))?;
    validator
        .validate(value)
        .map_err(|error| anyhow!("Invalid tool arguments at {}: {error}", error.instance_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_nested_fields_integer_types_and_string_constraints() {
        let schema = json!({"type":"object","additionalProperties":false,"properties":{"items":{"type":"array","items":{"type":"integer"}},"name":{"type":"string","minLength":2,"pattern":"^[a-z]+$"}},"required":["items","name"]});
        assert!(validate(&schema, &json!({"items":[1,2],"name":"valid"})).is_ok());
        assert!(validate(&schema, &json!({"items":[1.5],"name":"valid"})).is_err());
        assert!(validate(&schema, &json!({"items":[],"name":"valid","extra":true})).is_err());
        assert!(validate(&schema, &json!({"items":[],"name":"BAD"})).is_err());
    }
}
