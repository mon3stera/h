//! Lowering of tool JSON schemas into OpenAI strict function tool schemas.

use std::collections::{BTreeMap, BTreeSet};

use async_openai::types::responses::{FunctionTool, Tool as OpenAITool};
use serde_json::{Map, Value};

use super::OpenAIProvider;
use crate::tool::ToolDefinition;

impl OpenAIProvider {
    pub(super) fn sanitize_schema(schema: &Value) -> anyhow::Result<Value> {
        let mut schema = schema.clone();
        let definitions = schema
            .as_object()
            .and_then(|object| object.get("$defs").or_else(|| object.get("definitions")))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        Self::sanitize_schema_node(&mut schema, &definitions)?;

        if let Value::Object(object) = &mut schema {
            object.remove("$defs");
            object.remove("definitions");
        }

        super::super::schema::sanitize(&schema)
    }

    fn sanitize_schema_node(
        schema: &mut Value,
        definitions: &Map<String, Value>,
    ) -> anyhow::Result<()> {
        let Value::Object(object) = schema else {
            return Ok(());
        };

        if let Some(reference) = object
            .get("$ref")
            .and_then(Value::as_str)
            .map(str::to_owned)
            && let Some(name) = reference
                .strip_prefix("#/$defs/")
                .or_else(|| reference.strip_prefix("#/definitions/"))
            && let Some(definition) = definitions.get(name)
        {
            let annotations = std::mem::take(object);
            let mut resolved = definition.clone();
            Self::sanitize_schema_node(&mut resolved, definitions)?;

            let Value::Object(resolved) = resolved else {
                anyhow::bail!(
                    "OpenAI tool schema reference {reference:?} did not resolve to an object"
                );
            };

            *object = resolved;
            for (keyword, value) in annotations {
                if keyword != "$ref" {
                    object.insert(keyword, value);
                }
            }
        }

        for keyword in [
            "$schema",
            "$id",
            "title",
            "examples",
            "deprecated",
            "readOnly",
            "writeOnly",
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
            "minLength",
            "maxLength",
            "pattern",
            "maxItems",
            "uniqueItems",
            "contains",
            "minContains",
            "maxContains",
            "minProperties",
            "maxProperties",
            "patternProperties",
            "propertyNames",
            "dependentRequired",
            "dependentSchemas",
            "if",
            "then",
            "else",
            "not",
            "unevaluatedProperties",
            "unevaluatedItems",
        ] {
            object.remove(keyword);
        }

        Self::sanitize_format(object);

        if object.contains_key("oneOf") {
            Self::lower_one_of(object, definitions)?;
        }

        if Self::is_open_schema(object) {
            object.insert("type".to_owned(), Value::String("object".to_owned()));
            return Ok(());
        }

        let is_object = Self::has_type(object, "object") || object.contains_key("properties");
        if is_object {
            Self::sanitize_object_schema(object, definitions)?;
        }

        if let Some(items) = object.get_mut("items") {
            Self::sanitize_schema_node(items, definitions)?;
        }

        for keyword in ["anyOf", "allOf"] {
            if let Some(Value::Array(branches)) = object.get_mut(keyword) {
                for branch in branches {
                    Self::sanitize_schema_node(branch, definitions)?;
                }
            }
        }

        Ok(())
    }

    fn is_open_schema(schema: &Map<String, Value>) -> bool {
        [
            "type",
            "$ref",
            "const",
            "enum",
            "oneOf",
            "anyOf",
            "allOf",
            "properties",
            "items",
        ]
        .iter()
        .all(|keyword| !schema.contains_key(*keyword))
    }

    fn supports_strict(schema: &Value) -> bool {
        let Value::Object(schema) = schema else {
            return true;
        };

        if Self::has_type(schema, "object")
            && schema.get("additionalProperties") != Some(&Value::Bool(false))
        {
            return false;
        }

        if let Some(Value::Object(properties)) = schema.get("properties")
            && properties
                .values()
                .any(|property| !Self::supports_strict(property))
        {
            return false;
        }

        if let Some(items) = schema.get("items")
            && !Self::supports_strict(items)
        {
            return false;
        }

        for keyword in ["anyOf", "allOf"] {
            if let Some(Value::Array(branches)) = schema.get(keyword)
                && branches.iter().any(|branch| !Self::supports_strict(branch))
            {
                return false;
            }
        }

        true
    }

    fn sanitize_object_schema(
        schema: &mut Map<String, Value>,
        definitions: &Map<String, Value>,
    ) -> anyhow::Result<()> {
        let property_names = match schema.get_mut("properties") {
            Some(Value::Object(properties)) => {
                let property_names = properties.keys().cloned().collect::<Vec<_>>();

                for property_schema in properties.values_mut() {
                    Self::sanitize_schema_node(property_schema, definitions)?;
                }

                property_names
            }
            _ => Vec::new(),
        };

        schema.insert("additionalProperties".to_owned(), Value::Bool(false));
        schema.insert(
            "required".to_owned(),
            Value::Array(property_names.into_iter().map(Value::String).collect()),
        );
        Ok(())
    }

    fn lower_one_of(
        schema: &mut Map<String, Value>,
        definitions: &Map<String, Value>,
    ) -> anyhow::Result<()> {
        let Some(Value::Array(branches)) = schema.remove("oneOf") else {
            return Ok(());
        };

        if Self::lower_const_enum(schema, &branches)? {
            return Ok(());
        }

        if Self::lower_tagged_object_union(schema, &branches, definitions)? {
            return Ok(());
        }

        anyhow::bail!(
            "OpenAI strict tool schema does not support oneOf unless it is a documented enum or internally tagged object union"
        );
    }

    fn is_string_or_untyped(schema: &Map<String, Value>) -> bool {
        match schema.get("type") {
            None => true,
            Some(Value::String(kind)) => kind == "string",
            _ => false,
        }
    }

    fn lower_const_enum(
        schema: &mut Map<String, Value>,
        branches: &[Value],
    ) -> anyhow::Result<bool> {
        if branches.is_empty() {
            return Ok(false);
        }

        let mut values = Vec::with_capacity(branches.len());
        let mut seen = BTreeSet::new();
        let mut descriptions = Vec::new();

        for branch in branches {
            let Value::Object(branch) = branch else {
                return Ok(false);
            };
            let Some(value) = branch.get("const").and_then(Value::as_str) else {
                return Ok(false);
            };
            if !Self::is_string_or_untyped(branch)
                || branch
                    .keys()
                    .any(|key| !matches!(key.as_str(), "const" | "type" | "description" | "title"))
            {
                return Ok(false);
            }
            if !seen.insert(value.to_owned()) {
                anyhow::bail!("OpenAI strict tool schema enum repeats oneOf value {value:?}");
            }

            values.push(Value::String(value.to_owned()));
            if let Some(description) = branch.get("description").and_then(Value::as_str) {
                descriptions.push(format!("- `{value}`: {description}"));
            }
        }

        schema.insert("type".to_owned(), Value::String("string".to_owned()));
        schema.insert("enum".to_owned(), Value::Array(values));
        Self::append_description(schema, "Allowed values", descriptions);
        Ok(true)
    }

    fn lower_tagged_object_union(
        schema: &mut Map<String, Value>,
        branches: &[Value],
        definitions: &Map<String, Value>,
    ) -> anyhow::Result<bool> {
        if branches.is_empty() {
            return Ok(false);
        }

        let mut discriminator_candidates: Option<BTreeSet<String>> = None;
        for branch in branches {
            let Value::Object(branch) = branch else {
                return Ok(false);
            };
            if !Self::has_type(branch, "object")
                || branch.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "type"
                            | "properties"
                            | "required"
                            | "description"
                            | "title"
                            | "additionalProperties"
                    )
                })
                || !matches!(
                    branch.get("additionalProperties"),
                    None | Some(Value::Bool(false))
                )
            {
                return Ok(false);
            }
            let Some(Value::Object(properties)) = branch.get("properties") else {
                return Ok(false);
            };
            let required = Self::required_property_names(branch);
            let candidates = properties
                .iter()
                .filter_map(|(name, property)| {
                    let property = property.as_object()?;
                    let value = property.get("const")?.as_str()?;
                    (required.contains(name)
                        && Self::is_string_or_untyped(property)
                        && !value.is_empty())
                    .then(|| name.clone())
                })
                .collect::<BTreeSet<_>>();

            discriminator_candidates = Some(match discriminator_candidates {
                Some(candidates_so_far) => candidates_so_far
                    .intersection(&candidates)
                    .cloned()
                    .collect(),
                None => candidates,
            });
        }

        let Some(discriminator) = discriminator_candidates.and_then(|mut candidates| {
            (candidates.len() == 1).then(|| candidates.pop_first().expect("one candidate"))
        }) else {
            return Ok(false);
        };

        let mut action_values = Vec::with_capacity(branches.len());
        let mut action_descriptions = Vec::with_capacity(branches.len());
        let mut properties = BTreeMap::<String, Value>::new();
        let mut property_count = BTreeMap::<String, usize>::new();
        let mut nullable_properties = BTreeSet::new();
        let mut property_descriptions = BTreeMap::<String, BTreeSet<(String, String)>>::new();

        for branch in branches {
            let Value::Object(branch) = branch else {
                unreachable!("validated above");
            };
            let Value::Object(branch_properties) =
                branch.get("properties").expect("validated above")
            else {
                unreachable!("validated above");
            };
            let required = Self::required_property_names(branch);
            let action = branch_properties
                .get(&discriminator)
                .and_then(Value::as_object)
                .and_then(|property| property.get("const"))
                .and_then(Value::as_str)
                .expect("validated discriminator")
                .to_owned();

            if action_values.iter().any(|value| value == &action) {
                anyhow::bail!(
                    "OpenAI strict tool schema tagged union repeats discriminator value {action:?}"
                );
            }

            let variant_description = branch
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("No description provided.");
            let required_for_action = required
                .iter()
                .filter(|field| field.as_str() != discriminator)
                .cloned()
                .collect::<Vec<_>>();
            let required_summary = if required_for_action.is_empty() {
                "No additional fields are required.".to_owned()
            } else {
                format!(
                    "Required fields: {}.",
                    required_for_action
                        .iter()
                        .map(|field| format!("`{field}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            action_descriptions.push(format!(
                "- `{action}`: {variant_description} {required_summary}"
            ));
            action_values.push(action.clone());

            for (name, property) in branch_properties {
                if name == &discriminator {
                    continue;
                }

                let mut property = property.clone();
                Self::sanitize_schema_node(&mut property, definitions)?;
                let (normalized_property, nullable) = Self::normalized_non_null_schema(&property)?;
                if let Some(existing) = properties.get(name) {
                    if !Self::schemas_match_ignoring_descriptions(existing, &normalized_property) {
                        anyhow::bail!(
                            "OpenAI strict tool schema cannot flatten tagged union property {name:?} because variants use incompatible schemas"
                        );
                    }
                } else {
                    properties.insert(name.clone(), normalized_property);
                }

                *property_count.entry(name.clone()).or_default() += 1;
                if nullable || !required.contains(name) {
                    nullable_properties.insert(name.clone());
                }
                if let Some(description) = property
                    .as_object()
                    .and_then(|property| property.get("description"))
                    .and_then(Value::as_str)
                {
                    property_descriptions
                        .entry(name.clone())
                        .or_default()
                        .insert((action.clone(), description.to_owned()));
                }
            }
        }

        for (name, count) in &property_count {
            if *count != branches.len() {
                nullable_properties.insert(name.clone());
            }
        }
        for name in nullable_properties {
            let property = properties
                .get_mut(&name)
                .expect("every nullable property was recorded");
            Self::make_nullable(property)?;
        }

        let action_schema = serde_json::json!({
            "type": "string",
            "enum": action_values,
        });
        let mut flattened_properties = Map::new();
        flattened_properties.insert(discriminator.clone(), action_schema);
        for (name, property) in properties {
            flattened_properties.insert(name, property);
        }

        schema.insert("type".to_owned(), Value::String("object".to_owned()));
        schema.insert("properties".to_owned(), Value::Object(flattened_properties));
        schema.remove("required");
        schema.remove("additionalProperties");

        Self::append_description(schema, "Available actions", action_descriptions);
        let mut varying_field_descriptions = Vec::new();
        for (field, descriptions) in property_descriptions {
            let unique_descriptions = descriptions
                .iter()
                .map(|(_, description)| description)
                .collect::<BTreeSet<_>>();
            if unique_descriptions.len() > 1 {
                for (action, description) in descriptions {
                    varying_field_descriptions
                        .push(format!("- `{action}` / `{field}`: {description}"));
                }
            }
        }
        Self::append_description(
            schema,
            "Field descriptions that vary by action",
            varying_field_descriptions,
        );
        Self::append_description(
            schema,
            "Flattened action input",
            vec![
                "All listed fields must be present. Set fields unused by the selected action to `null`."
                    .to_owned(),
            ],
        );

        Ok(true)
    }

    fn required_property_names(schema: &Map<String, Value>) -> BTreeSet<String> {
        schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    }

    fn normalized_non_null_schema(schema: &Value) -> anyhow::Result<(Value, bool)> {
        let mut schema = schema.clone();
        let Value::Object(object) = &mut schema else {
            anyhow::bail!("OpenAI strict tool schema property must be an object");
        };

        let Some(kind) = object.remove("type") else {
            return Ok((schema, false));
        };
        let (kind, nullable) = match kind {
            Value::String(kind) if kind == "null" => {
                anyhow::bail!("OpenAI strict tool schema property cannot be null-only")
            }
            Value::String(kind) => (Value::String(kind), false),
            Value::Array(mut types) => {
                let nullable = types.iter().any(|kind| kind.as_str() == Some("null"));
                types.retain(|kind| kind.as_str() != Some("null"));
                let kind = match types.len() {
                    0 => anyhow::bail!("OpenAI strict tool schema property cannot be null-only"),
                    1 => types.remove(0),
                    _ => Value::Array(types),
                };
                (kind, nullable)
            }
            _ => anyhow::bail!("OpenAI strict tool schema property has an invalid type"),
        };
        object.insert("type".to_owned(), kind);

        Ok((schema, nullable))
    }

    fn make_nullable(schema: &mut Value) -> anyhow::Result<()> {
        let Value::Object(object) = schema else {
            anyhow::bail!("OpenAI strict tool schema property must be an object");
        };
        let Some(kind) = object.remove("type") else {
            anyhow::bail!("OpenAI strict tool schema cannot make an untyped property nullable");
        };

        let nullable_kind = match kind {
            Value::String(kind) if kind == "null" => {
                anyhow::bail!("OpenAI strict tool schema property cannot be null-only")
            }
            Value::String(kind) => {
                Value::Array(vec![Value::String(kind), Value::String("null".to_owned())])
            }
            Value::Array(mut kinds) => {
                if !kinds.iter().any(|kind| kind.as_str() == Some("null")) {
                    kinds.push(Value::String("null".to_owned()));
                }
                Value::Array(kinds)
            }
            _ => anyhow::bail!("OpenAI strict tool schema property has an invalid type"),
        };
        object.insert("type".to_owned(), nullable_kind);
        Ok(())
    }

    fn schemas_match_ignoring_descriptions(left: &Value, right: &Value) -> bool {
        fn strip_descriptions(value: &Value) -> Value {
            match value {
                Value::Object(object) => Value::Object(
                    object
                        .iter()
                        .filter(|(key, _)| !matches!(key.as_str(), "description" | "title"))
                        .map(|(key, value)| (key.clone(), strip_descriptions(value)))
                        .collect(),
                ),
                Value::Array(values) => {
                    Value::Array(values.iter().map(strip_descriptions).collect())
                }
                value => value.clone(),
            }
        }

        strip_descriptions(left) == strip_descriptions(right)
    }

    fn append_description(schema: &mut Map<String, Value>, heading: &str, lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }

        let section = format!("{heading}:\n{}", lines.join("\n"));
        let description = schema
            .get("description")
            .and_then(Value::as_str)
            .filter(|description| !description.is_empty())
            .map(|description| format!("{description}\n\n{section}"))
            .unwrap_or(section);
        schema.insert("description".to_owned(), Value::String(description));
    }

    fn has_type(schema: &Map<String, Value>, expected: &str) -> bool {
        match schema.get("type") {
            Some(Value::String(kind)) => kind == expected,
            Some(Value::Array(types)) => types.iter().any(|kind| kind.as_str() == Some(expected)),
            _ => false,
        }
    }

    fn sanitize_format(schema: &mut Map<String, Value>) {
        const SUPPORTED_FORMATS: &[&str] = &[
            "date-time",
            "time",
            "date",
            "duration",
            "email",
            "hostname",
            "uri",
            "ipv4",
            "ipv6",
            "uuid",
        ];

        let supported = schema
            .get("format")
            .and_then(Value::as_str)
            .is_some_and(|format| SUPPORTED_FORMATS.contains(&format));

        if schema.contains_key("format") && !supported {
            schema.remove("format");
        }
    }

    pub(super) fn compile_tool(spec: ToolDefinition) -> anyhow::Result<OpenAITool> {
        let parameters = Self::sanitize_schema(&spec.arguments)?;
        let strict = Self::supports_strict(&parameters);

        Ok(FunctionTool {
            name: spec.name,
            parameters: Some(parameters),
            strict: Some(strict),
            description: Some(spec.description),
            defer_loading: Some(false),
        }
        .into())
    }
}
