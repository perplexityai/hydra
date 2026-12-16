//! Renders Code Mode function signatures and argument constraints for the model.

use hydra_code_mode_daemon::FunctionDefinition;
use serde_json::{Map, Value};

const EXEC: &str = include_str!("../prompts/exec.md");
/// Execution guidance followed by each primary function's section.
pub(crate) fn exec(functions: &[FunctionDefinition]) -> String {
    let mut primary: Vec<_> = functions.iter().filter(|f| !f.deferred).collect();
    primary.sort_by(|left, right| left.name.cmp(&right.name));
    let mut sections = vec![EXEC.trim_end().to_owned()];
    if !primary.is_empty() {
        sections.push("## Available tools".to_owned());
    }
    sections.extend(primary.into_iter().map(function));
    sections.join("\n\n")
}

/// A function's heading, description, and TypeScript declaration; also its
/// `ALL_TOOLS` description.
pub(crate) fn function(function: &FunctionDefinition) -> String {
    let FunctionDefinition {
        name,
        description,
        input_schema,
        output_schema,
        ..
    } = function;
    let declaration = format!(
        "declare const tools: {{\n  {name}(args: {}): Promise<{}>;\n}};",
        schema(input_schema, 1),
        schema(output_schema, 1)
    );
    let longest_backticks = declaration
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(3.max(longest_backticks + 1));
    [
        format!("### `{name}`"),
        description.trim().to_owned(),
        format!("{fence}ts\n{declaration}\n{fence}"),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

fn schema(schema: &Value, indent: usize) -> String {
    let Value::Object(schema) = schema else {
        return if *schema == Value::Bool(false) {
            "never"
        } else {
            "unknown"
        }
        .into();
    };
    if let Some(value) = schema.get("const") {
        return value.to_string();
    }
    if let Some(Value::Array(values)) = schema.get("enum")
        && !values.is_empty()
    {
        return join(values.iter().map(Value::to_string));
    }
    if let Some(variants) = ["anyOf", "oneOf"]
        .into_iter()
        .filter_map(|key| schema.get(key)?.as_array())
        .find(|variants| !variants.is_empty())
    {
        return join(variants.iter().map(|variant| self::schema(variant, indent)));
    }
    match schema.get("type") {
        Some(Value::Array(types)) => join(
            types
                .iter()
                .map(|schema_type| type_name(schema, schema_type, indent)),
        ),
        Some(schema_type @ Value::String(_)) => type_name(schema, schema_type, indent),
        _ if schema.contains_key("properties") => object(schema, indent),
        _ => "unknown".into(),
    }
}

fn type_name(schema: &Map<String, Value>, schema_type: &Value, indent: usize) -> String {
    match schema_type.as_str() {
        Some("string") => "string".into(),
        Some("number" | "integer") => "number".into(),
        Some("boolean") => "boolean".into(),
        Some("null") => "null".into(),
        Some("array") => format!(
            "Array<{}>",
            self::schema(schema.get("items").unwrap_or(&Value::Null), indent)
        ),
        Some("object") => object(schema, indent),
        _ => "unknown".into(),
    }
}

fn object(schema: &Map<String, Value>, indent: usize) -> String {
    let Some(Value::Object(properties)) = schema.get("properties") else {
        if let Some(additional) = schema.get("additionalProperties")
            && additional.is_object()
        {
            return format!("Record<string, {}>", self::schema(additional, indent));
        }
        return "Record<string, unknown>".into();
    };
    if properties.is_empty() {
        return "{}".into();
    }
    let required = schema.get("required").and_then(Value::as_array);
    let prefix = "  ".repeat(indent + 1);
    let fields = properties.iter().map(|(name, property)| {
        let mut lines: Vec<_> = property
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .lines()
            .map(|line| format!("{prefix}// {line}"))
            .collect();
        let constraints = [
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "minItems",
            "maxItems",
            "minLength",
            "maxLength",
            "default",
        ]
        .into_iter()
        .filter_map(|key| property.get(key).map(|value| format!("{key}: {value}")))
        .collect::<Vec<_>>();
        if !constraints.is_empty() {
            lines.push(format!("{prefix}// {}", constraints.join("; ")));
        }
        let optional = if required.is_some_and(|required| required.iter().any(|r| r == name)) {
            ""
        } else {
            "?"
        };
        let key = if is_identifier(name) {
            name.clone()
        } else {
            Value::from(name.as_str()).to_string()
        };
        lines.push(format!(
            "{prefix}{key}{optional}: {};",
            self::schema(property, indent + 1)
        ));
        lines.join("\n")
    });
    format!(
        "{{\n{}\n{}}}",
        fields.collect::<Vec<_>>().join("\n"),
        "  ".repeat(indent)
    )
}

fn join(parts: impl Iterator<Item = String>) -> String {
    parts.collect::<Vec<_>>().join(" | ")
}

fn is_identifier(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|first| !first.is_ascii_digit())
        && name
            .chars()
            .all(|character| matches!(character, '_' | '$') || character.is_ascii_alphanumeric())
}
