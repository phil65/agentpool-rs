//! A JSON Schema as a tree of fields.

use serde_json::Value;

/// One field of a form: a property of an object, the item of a list, or the whole schema.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    /// Name of the property, empty for an item and for the whole schema.
    pub name: String,
    /// The schema's `title`, else the name.
    pub label: String,
    pub description: Option<String>,
    pub required: bool,
    pub default: Option<Value>,
    pub kind: Kind,
}

/// What is entered in a field, with its limits.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Text {
        min_length: Option<u64>,
        max_length: Option<u64>,
        format: Option<Format>,
    },
    Integer {
        minimum: Option<i64>,
        maximum: Option<i64>,
    },
    Number {
        minimum: Option<f64>,
        maximum: Option<f64>,
    },
    Boolean,
    /// One of several.
    Choice {
        options: Vec<Choice>,
    },
    /// Several of several.
    Choices {
        options: Vec<Choice>,
        min_items: Option<u64>,
        max_items: Option<u64>,
    },
    /// An object with its properties.
    Group {
        fields: Vec<Field>,
    },
    /// An array with a row for each item.
    List {
        item: Box<Field>,
        min_items: Option<u64>,
        max_items: Option<u64>,
    },
    /// Anything else, entered as JSON text.
    Json,
}

/// A `format` that is checked. Others are only annotations, as in JSON Schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Email,
    Uri,
    /// `YYYY-MM-DD`.
    Date,
    /// RFC 3339, e.g. `2026-11-30T14:00:00+01:00`.
    DateTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub value: Value,
    pub label: String,
    pub description: Option<String>,
}

impl Field {
    pub(crate) fn from_schema(name: &str, schema: &Value, required: bool) -> Self {
        Self {
            name: name.to_owned(),
            label: string(schema, "title").unwrap_or_else(|| name.to_owned()),
            description: string(schema, "description"),
            required,
            default: schema.get("default").cloned(),
            kind: Kind::from_schema(schema),
        }
    }
}

impl Kind {
    fn from_schema(schema: &Value) -> Self {
        if let Some(options) = choices(schema) {
            return Self::Choice { options };
        }
        let combined = ["$ref", "anyOf", "oneOf", "allOf", "const"];
        if combined.iter().any(|key| schema.get(key).is_some()) {
            return Self::Json;
        }
        let count = |key: &str, round: fn(f64) -> f64| {
            let value = &schema[key];
            value.as_u64().or_else(|| {
                let n = value.as_f64()?;
                (n >= 0.0).then(|| round(n) as u64)
            })
        };
        let integer = |key: &str, round: fn(f64) -> f64| {
            let value = &schema[key];
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|n| round(n) as i64))
        };
        match schema["type"].as_str() {
            Some("string") => Self::Text {
                min_length: count("minLength", f64::ceil),
                max_length: count("maxLength", f64::floor),
                format: match schema["format"].as_str() {
                    Some("email") => Some(Format::Email),
                    Some("uri") => Some(Format::Uri),
                    Some("date") => Some(Format::Date),
                    Some("date-time") => Some(Format::DateTime),
                    _ => None,
                },
            },
            Some("integer") => Self::Integer {
                minimum: integer("minimum", f64::ceil),
                maximum: integer("maximum", f64::floor),
            },
            Some("number") => Self::Number {
                minimum: schema["minimum"].as_f64(),
                maximum: schema["maximum"].as_f64(),
            },
            Some("boolean") => Self::Boolean,
            Some("array") if schema["items"].is_object() && schema.get("prefixItems").is_none() => {
                let min_items = count("minItems", f64::ceil);
                let max_items = count("maxItems", f64::floor);
                match choices(&schema["items"]) {
                    Some(options) => Self::Choices {
                        options,
                        min_items,
                        max_items,
                    },
                    None => Self::List {
                        item: Box::new(Field::from_schema("", &schema["items"], true)),
                        min_items,
                        max_items,
                    },
                }
            }
            Some("object") | None => {
                // Without declared properties an object is a map with names of one's own.
                let Some(properties) = schema["properties"].as_object() else {
                    return Self::Json;
                };
                let any = schema.get("additionalProperties");
                if properties.is_empty() && any.is_some_and(|any| *any != Value::Bool(false)) {
                    return Self::Json;
                }
                let required = schema["required"].as_array();
                let required = |name: &str| required.is_some_and(|r| r.iter().any(|n| n == name));
                Self::Group {
                    fields: properties
                        .iter()
                        .map(|(name, schema)| Field::from_schema(name, schema, required(name)))
                        .collect(),
                }
            }
            _ => Self::Json,
        }
    }
}

/// The options of a schema that is a choice: `enum`, or `oneOf` with a `const` and a `title` each.
/// MCP writes `anyOf` instead of `oneOf` in the items of an array.
fn choices(schema: &Value) -> Option<Vec<Choice>> {
    if let Some(titled) = ["oneOf", "anyOf"]
        .iter()
        .find_map(|key| schema[*key].as_array())
    {
        let option = |option: &Value| {
            let value = option.get("const")?;
            Some(Choice {
                value: value.clone(),
                label: string(option, "title").unwrap_or_else(|| shown(value)),
                description: string(option, "description"),
            })
        };
        return titled
            .iter()
            .map(option)
            .collect::<Option<Vec<_>>>()
            .filter(|options| !options.is_empty());
    }
    let values = schema["enum"].as_array().filter(|v| !v.is_empty())?;
    let option = |value: &Value| Choice {
        value: value.clone(),
        label: shown(value),
        description: None,
    };
    Some(values.iter().map(option).collect())
}

/// A value as text: a string as it is, anything else as JSON.
pub(crate) fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

fn string(schema: &Value, key: &str) -> Option<String> {
    schema[key].as_str().map(str::to_owned)
}
