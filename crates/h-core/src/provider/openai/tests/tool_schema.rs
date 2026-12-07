//! Strict tool schema sanitization and lowering tests.

use super::*;
use crate::tool::{BashToolArgs, WriteFileToolArgs};

#[test]
fn sanitizes_schemars_schema_for_openai_strict_tools() {
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "SearchArguments",
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "minLength": 1
            },
            "limit": {
                "type": ["integer", "null"],
                "format": "uint32",
                "minimum": 0
            },
            "options": {
                "$ref": "#/$defs/SearchOptions",
                "description": "Search options."
            }
        },
        "required": ["query"],
        "$defs": {
            "SearchOptions": {
                "type": "object",
                "properties": {
                    "include_archived": {
                        "type": "boolean"
                    }
                },
                "required": ["include_archived"]
            }
        }
    });

    let sanitized = OpenAIProvider::sanitize_schema(&schema).unwrap();

    assert_eq!(
        sanitized,
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string"
                },
                "limit": {
                    "type": ["integer", "null"]
                },
                "options": {
                    "type": "object",
                    "description": "Search options.",
                    "properties": {
                        "include_archived": {
                            "type": "boolean"
                        }
                    },
                    "required": ["include_archived"],
                    "additionalProperties": false
                }
            },
            "required": ["limit", "options", "query"],
            "additionalProperties": false
        })
    );
}

#[test]
fn uses_non_strict_mode_for_open_object_properties() {
    let tool = OpenAIProvider::compile_tool(ToolDefinition {
        name: "get_outgoing_calls".to_owned(),
        description: "Get outgoing calls.".to_owned(),
        arguments: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "item": {
                    "description": "The call hierarchy item to get calls for."
                }
            },
            "required": ["item"]
        }),
    })
    .unwrap();
    let tool = serde_json::to_value(tool).unwrap();
    let item = &tool["parameters"]["properties"]["item"];

    assert_eq!(item["type"], "object");
    assert!(item.get("additionalProperties").is_none());
    assert_eq!(tool["strict"], false);
}

#[test]
fn sanitizes_write_file_schema_for_openai_strict_tools() {
    let schema = serde_json::to_value(schemars::schema_for!(WriteFileToolArgs)).unwrap();
    let sanitized = OpenAIProvider::sanitize_schema(&schema).unwrap();

    assert_eq!(
        sanitized,
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path."
                },
                "content": {
                    "type": "string",
                    "description": "Content to write."
                },
                "mode": {
                    "type": "string",
                    "enum": ["overwrite", "append"],
                    "description": "Write mode. `overwrite` replaces the file; `append` adds content to the end. Defaults to `overwrite`."
                }
            },
            "required": ["content", "mode", "path"],
            "additionalProperties": false
        })
    );
}

#[test]
fn lowers_bash_tagged_union_for_openai_strict_tools() {
    let schema = serde_json::to_value(schemars::schema_for!(BashToolArgs)).unwrap();
    assert!(schema.get("oneOf").is_some());

    let sanitized = OpenAIProvider::sanitize_schema(&schema).unwrap();
    let description = sanitized["description"].as_str().unwrap();

    assert_eq!(sanitized["type"], "object");
    assert_eq!(sanitized["additionalProperties"], false);
    assert_eq!(
        sanitized["required"],
        json!(["action", "brief", "command", "input", "session_id"])
    );
    assert_eq!(
        sanitized["properties"]["action"],
        json!({
            "type": "string",
            "enum": [
                "run_blocking",
                "run_background",
                "log_file_path",
                "send",
                "view",
                "wait",
                "terminate"
            ]
        })
    );
    assert_eq!(
        sanitized["properties"]["brief"]["type"],
        json!(["boolean", "null"])
    );
    assert_eq!(
        sanitized["properties"]["command"]["type"],
        json!(["string", "null"])
    );
    assert_eq!(
        sanitized["properties"]["input"]["type"],
        json!(["string", "null"])
    );
    assert_eq!(
        sanitized["properties"]["session_id"]["type"],
        json!(["string", "null"])
    );
    assert!(!sanitized.to_string().contains("oneOf"));
    assert!(!sanitized.to_string().contains("$defs"));

    for expected in [
        "`run_blocking`: Run a command and block until it completes. Required fields: `command`.",
        "`run_background`: Spawn a command in the background without waiting for completion. Required fields: `command`.",
        "`log_file_path`: Get the log file path containing a session's historical inputs and outputs. Required fields: `session_id`.",
        "`send`: Send input or a command to a running background terminal session. Required fields: `input`, `session_id`.",
        "`view`: Get the buffered output generated since the last view for a running session. Required fields: `session_id`.",
        "`wait`: Wait until the running command in a background terminal session exits. Required fields: `session_id`.",
        "`terminate`: Kill the running command in a background terminal session. Required fields: `session_id`.",
        "Set fields unused by the selected action to `null`.",
    ] {
        assert!(
            description.contains(expected),
            "missing {expected:?} in {description:?}"
        );
    }
}

#[test]
fn lowers_documented_const_enum_and_aggregates_descriptions() {
    let schema = json!({
        "oneOf": [
            {"type": "string", "const": "alpha", "description": "Choose alpha."},
            {"type": "string", "const": "beta", "description": "Choose beta."}
        ]
    });

    let sanitized = OpenAIProvider::sanitize_schema(&schema).unwrap();

    assert_eq!(sanitized["type"], "string");
    assert_eq!(sanitized["enum"], json!(["alpha", "beta"]));
    assert_eq!(
        sanitized["description"],
        "Allowed values:\n- `alpha`: Choose alpha.\n- `beta`: Choose beta."
    );
}

#[test]
fn lowers_nested_tagged_union() {
    let schema = json!({
        "type": "object",
        "properties": {
            "operation": {
                "oneOf": [
                    {
                        "type": "object",
                        "description": "Read a value.",
                        "properties": {
                            "kind": {"type": "string", "const": "read"},
                            "path": {"type": "string"}
                        },
                        "required": ["kind", "path"]
                    },
                    {
                        "type": "object",
                        "description": "List values.",
                        "properties": {
                            "kind": {"type": "string", "const": "list"}
                        },
                        "required": ["kind"]
                    }
                ]
            }
        },
        "required": ["operation"]
    });

    let sanitized = OpenAIProvider::sanitize_schema(&schema).unwrap();
    let operation = &sanitized["properties"]["operation"];

    assert_eq!(operation["type"], "object");
    assert_eq!(
        operation["properties"]["kind"]["enum"],
        json!(["read", "list"])
    );
    assert_eq!(
        operation["properties"]["path"]["type"],
        json!(["string", "null"])
    );
    assert!(!sanitized.to_string().contains("oneOf"));
}

#[test]
fn rejects_unsupported_and_incompatible_one_of_schemas() {
    let arbitrary = json!({
        "oneOf": [
            {"type": "string"},
            {"type": "integer"}
        ]
    });
    let incompatible = json!({
        "oneOf": [
            {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "const": "text"},
                    "value": {"type": "string"}
                },
                "required": ["kind", "value"]
            },
            {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "const": "number"},
                    "value": {"type": "integer"}
                },
                "required": ["kind", "value"]
            }
        ]
    });

    assert!(
        OpenAIProvider::sanitize_schema(&arbitrary)
            .unwrap_err()
            .to_string()
            .contains("does not support oneOf")
    );
    assert!(
        OpenAIProvider::sanitize_schema(&incompatible)
            .unwrap_err()
            .to_string()
            .contains("incompatible schemas")
    );
}
