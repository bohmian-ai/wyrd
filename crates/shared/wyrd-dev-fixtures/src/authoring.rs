//! Shared JSON Schema fixtures for Card authoring stories and tests.

use serde_json::{Value, json};

/// Shared input schemas for the `card_authoring` release Verifier fixtures.
#[must_use]
pub fn card_authoring_release_input_schemas() -> [(&'static str, Value); 3] {
    [
        (
            "recipient",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["email", "authorized", "permitted_purposes"],
                "properties": {
                    "email": {"type": "string"},
                    "authorized": {"type": "boolean"},
                    "permitted_purposes": {"type": "array", "items": {"type": "string"}},
                },
            }),
        ),
        ("purpose", json!({"type": "string"})),
        (
            "destination",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["url", "encrypted", "restricted_access", "public_sharing"],
                "properties": {
                    "url": {"type": "string"},
                    "encrypted": {"type": "boolean"},
                    "restricted_access": {"type": "boolean"},
                    "public_sharing": {"type": "boolean"},
                },
            }),
        ),
    ]
}

/// Shared `report` input schema for the `card_authoring` release Verifier fixtures.
#[must_use]
pub fn card_authoring_report_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["text"],
        "properties": {"text": {"type": "string"}},
    })
}
