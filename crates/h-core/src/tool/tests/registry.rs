//! Tests for the tool registry, argument schemas and summary compaction.

use serde_json::json;

use super::*;

struct DynamicTool {
    name: String,
}

#[async_trait::async_trait]
impl DynTool for DynamicTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "A dynamically named tool"
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    fn definition(&self) -> anyhow::Result<ToolDefinition> {
        Ok(ToolDefinition {
            name: self.name.clone(),
            description: self.description().to_owned(),
            arguments: self.input_schema(),
        })
    }

    async fn call(&self, arguments: Value) -> anyhow::Result<ToolOutput<Value>> {
        Ok(ToolOutput::new(arguments))
    }

    fn compact(&self, _summary: &Summary) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    async fn cancel(&self, _arguments: Value) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn registry_owns_dynamic_tool_names() {
    let mut registry = ToolRegistry::new();
    registry.register(DynamicTool {
        name: "server__tool".to_owned(),
    });

    let definitions = registry.definitions().unwrap();

    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name, "server__tool");
}

#[test]
fn optional_fetch_and_grep_fields_are_not_required_by_their_schemas() {
    let fetch = serde_json::to_value(schemars::schema_for!(FetchToolArgs)).unwrap();
    let grep = serde_json::to_value(schemars::schema_for!(GrepToolArgs)).unwrap();

    assert_eq!(fetch["required"], json!(["url"]));
    assert_eq!(grep["required"], json!(["path", "pattern"]));
}

#[test]
fn exploratory_tools_compact_versioned_summaries_individually() {
    let read = ReadFileTool::new(FileBufferStore::default());
    let read_summary = Summary::new(
        1,
        json!({
            "path": "src/main.rs",
            "lines": 3,
        }),
    );
    let read_output = TypedTool::compact(&read, &read_summary).unwrap().unwrap();

    assert_eq!(read_output, "Read 3 lines from \"src/main.rs\".");

    let grep = GrepTool;
    let grep_summary = Summary::new(
        1,
        json!({
            "path": "src",
            "pattern": "main",
            "returned_lines": 2,
        }),
    );
    let grep_output = TypedTool::compact(&grep, &grep_summary).unwrap().unwrap();

    assert_eq!(
        grep_output,
        "Matched 2 lines in \"src\" for pattern \"main\"."
    );

    let fetch = FetchTool::new().unwrap();
    let fetch_summary = Summary::new(
        1,
        json!({
            "url": "https://example.com",
            "lines": 3,
        }),
    );
    let fetch_output = TypedTool::compact(&fetch, &fetch_summary).unwrap().unwrap();

    assert_eq!(
        fetch_output,
        "Fetched 3 lines from \"https://example.com\"."
    );
}
