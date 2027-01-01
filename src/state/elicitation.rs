//! The form of an elicitation: its fields, and the answer from what was entered.

use agentpool_core::services::agent::{
    ElicitationChoice, ElicitationField, ElicitationFieldKind, ElicitationValue, TextFormat,
};
use rune::TextEdit;
use schema_form::{Choice, Field, Form, Format, Kind};
use serde_json::Value;

pub fn elicitation_form(fields: &[ElicitationField]) -> Form<TextEdit> {
    Form::from_fields(fields.iter().map(form_field).collect())
}

/// The answer to each field. An optional field left empty has none.
pub fn elicitation_values(
    fields: &[ElicitationField],
    value: &Value,
) -> Vec<(String, ElicitationValue)> {
    let answer = |field: &ElicitationField| {
        let value = value.get(&field.name)?;
        let value = match &field.kind {
            ElicitationFieldKind::Text { .. } | ElicitationFieldKind::SingleSelect { .. } => {
                ElicitationValue::String(value.as_str()?.to_owned())
            }
            ElicitationFieldKind::MultiSelect { .. } => {
                let picked = value.as_array()?.iter().filter_map(Value::as_str);
                ElicitationValue::StringArray(picked.map(str::to_owned).collect())
            }
            ElicitationFieldKind::Boolean { .. } => ElicitationValue::Boolean(value.as_bool()?),
            ElicitationFieldKind::Integer { .. } => ElicitationValue::Integer(value.as_i64()?),
            ElicitationFieldKind::Number { .. } => ElicitationValue::Number(value.as_f64()?),
        };
        Some((field.name.clone(), value))
    };
    fields.iter().filter_map(answer).collect()
}

fn form_field(field: &ElicitationField) -> Field {
    let (kind, default) = match &field.kind {
        ElicitationFieldKind::Text {
            default,
            min_length,
            max_length,
            format,
        } => (
            Kind::Text {
                min_length: min_length.map(Into::into),
                max_length: max_length.map(Into::into),
                format: format.as_ref().and_then(|format| match format {
                    TextFormat::Email => Some(Format::Email),
                    TextFormat::Uri => Some(Format::Uri),
                    TextFormat::Date => Some(Format::Date),
                    TextFormat::DateTime => Some(Format::DateTime),
                    TextFormat::Other(_) => None,
                }),
            },
            // An empty default is no answer.
            default.clone().filter(|d| !d.is_empty()).map(Value::from),
        ),
        ElicitationFieldKind::SingleSelect { options, default } => (
            Kind::Choice {
                options: options.iter().map(choice).collect(),
            },
            default.clone().map(Value::from),
        ),
        ElicitationFieldKind::MultiSelect {
            options,
            defaults,
            min_items,
            max_items,
        } => (
            Kind::Choices {
                options: options.iter().map(choice).collect(),
                // Required means here that something has to be picked.
                min_items: if field.required {
                    Some(min_items.unwrap_or(0).max(1))
                } else {
                    *min_items
                },
                max_items: *max_items,
            },
            Some(defaults.clone().into()),
        ),
        // A switch nobody has touched is a no.
        ElicitationFieldKind::Boolean { default } => {
            (Kind::Boolean, Some(default.unwrap_or(false).into()))
        }
        ElicitationFieldKind::Integer {
            default,
            minimum,
            maximum,
        } => (
            Kind::Integer {
                minimum: *minimum,
                maximum: *maximum,
            },
            default.map(Value::from),
        ),
        ElicitationFieldKind::Number {
            default,
            minimum,
            maximum,
        } => (
            Kind::Number {
                minimum: *minimum,
                maximum: *maximum,
            },
            default.map(Value::from),
        ),
    };
    Field {
        name: field.name.clone(),
        label: field.label.clone(),
        description: field.description.clone(),
        required: field.required,
        default,
        kind,
    }
}

fn choice(choice: &ElicitationChoice) -> Choice {
    Choice {
        value: choice.value.clone().into(),
        label: choice.label.clone(),
        description: choice.description.clone(),
    }
}
