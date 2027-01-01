//! Checks of what was entered in a field, and what may be entered, in words for the person.

use serde_json::Value;

use crate::schema::{Field, Format, Kind, shown};

/// The value of the text of a field, or what is wrong with it.
pub(crate) fn parse(kind: &Kind, text: &str) -> Result<Value, String> {
    match kind {
        Kind::Integer { minimum, maximum } => {
            let number: i64 = text
                .parse()
                .map_err(|_| "Enter a whole number, e.g. 42.".to_owned())?;
            in_range(number, *minimum, *maximum)?;
            Ok(number.into())
        }
        Kind::Number { minimum, maximum } => {
            let number = text.parse::<f64>().ok().filter(|n| n.is_finite());
            let number = number.ok_or("Enter a number, e.g. 3.5.")?;
            in_range(number, *minimum, *maximum)?;
            // `2` stays 2 and does not become 2.0.
            Ok(text.parse::<i64>().map_or(number.into(), Value::from))
        }
        Kind::Json => serde_json::from_str(text).map_err(|e| format!("Enter valid JSON: {e}.")),
        Kind::Text {
            min_length,
            max_length,
            format,
        } => {
            let length = text.chars().count() as u64;
            if let Some(min) = min_length.filter(|min| length < *min) {
                return Err(format!("Enter at least {min} characters."));
            }
            if let Some(max) = max_length.filter(|max| length > *max) {
                return Err(format!(
                    "Enter at most {max} characters ({length} entered)."
                ));
            }
            if let Some(format) = format {
                format.check(text)?;
            }
            Ok(text.into())
        }
        _ => Ok(text.into()),
    }
}

/// Whether a list has as many items as it must.
pub(crate) fn count(kind: &Kind, count: usize) -> Result<(), String> {
    let count = count as u64;
    let (verb, min, max) = match kind {
        Kind::Choices {
            min_items,
            max_items,
            ..
        } => ("Pick", min_items, max_items),
        Kind::List {
            min_items,
            max_items,
            ..
        } => ("Give", min_items, max_items),
        _ => return Ok(()),
    };
    if let Some(min) = min.filter(|min| count < *min) {
        return Err(format!("{verb} at least {min}."));
    }
    if let Some(max) = max.filter(|max| count > *max) {
        return Err(format!("{verb} at most {max} (now {count})."));
    }
    Ok(())
}

impl Field {
    /// What may be entered here, e.g. "Whole number · Between 1 and 10".
    pub fn hint(&self) -> Option<String> {
        let hint = match &self.kind {
            Kind::Text {
                min_length,
                max_length,
                format,
            } => {
                let length = match (min_length, max_length) {
                    // At least one character is what `required` says already.
                    (None | Some(0 | 1), None) => None,
                    (Some(min), Some(max)) if min == max => Some(format!("{min} characters")),
                    (Some(min @ 2..), Some(max)) => Some(format!("{min} to {max} characters")),
                    (_, Some(max)) => Some(format!("Up to {max} characters")),
                    (Some(min), None) => Some(format!("At least {min} characters")),
                };
                let format = format.map(|format| match format {
                    Format::Email => "Email address",
                    Format::Uri => "URL",
                    Format::Date => "Date (YYYY-MM-DD)",
                    Format::DateTime => "Date and time",
                });
                return join([format.map(str::to_owned), length]);
            }
            Kind::Integer { minimum, maximum } => {
                return join([Some("Whole number".into()), range(*minimum, *maximum)]);
            }
            Kind::Number { minimum, maximum } => {
                return join([Some("Number".into()), range(*minimum, *maximum)]);
            }
            Kind::Choices {
                min_items,
                max_items,
                ..
            } => items("Pick", *min_items, *max_items)?,
            Kind::List {
                min_items,
                max_items,
                ..
            } => items("Give", *min_items, *max_items)?,
            Kind::Json => "JSON".into(),
            Kind::Boolean | Kind::Choice { .. } | Kind::Group { .. } => return None,
        };
        Some(hint)
    }

    /// What an empty text field shows: the default that holds then, else an example.
    pub fn placeholder(&self) -> Option<String> {
        if let Some(default) = self.default.as_ref().filter(|d| !d.is_null())
            && !self.needs_input()
        {
            return Some(shown(default)).filter(|text| !text.is_empty());
        }
        let Kind::Text { format, .. } = &self.kind else {
            return None;
        };
        format.map(|format| format.example().to_owned())
    }
}

impl Format {
    fn example(self) -> &'static str {
        match self {
            Self::Email => "name@example.com",
            Self::Uri => "https://example.com",
            Self::Date => "2026-01-31",
            Self::DateTime => "2026-01-31T14:00:00+01:00",
        }
    }

    fn check(self, text: &str) -> Result<(), String> {
        let (ok, wanted) = match self {
            Self::Email => (is_email(text), "an email address"),
            Self::Uri => (is_absolute_uri(text), "a full URL with its scheme"),
            Self::Date => (is_date(text), "a date as YYYY-MM-DD"),
            Self::DateTime => (
                chrono::DateTime::parse_from_rfc3339(text).is_ok(),
                "a date and time with time zone",
            ),
        };
        if ok {
            return Ok(());
        }
        Err(format!("Enter {wanted}, e.g. {}.", self.example()))
    }
}

fn join<const N: usize>(parts: [Option<String>; N]) -> Option<String> {
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn items(verb: &str, min: Option<u64>, max: Option<u64>) -> Option<String> {
    Some(match (min.filter(|min| *min > 0), max) {
        (Some(min), Some(max)) if min == max => format!("{verb} {min}"),
        (Some(min), Some(max)) => format!("{verb} {min} to {max}"),
        (Some(min), None) => format!("{verb} at least {min}"),
        (None, Some(max)) => format!("{verb} up to {max}"),
        (None, None) => return None,
    })
}

fn range<T: std::fmt::Display>(minimum: Option<T>, maximum: Option<T>) -> Option<String> {
    match (minimum, maximum) {
        (Some(min), Some(max)) => Some(format!("Between {min} and {max}")),
        (Some(min), None) => Some(format!("At least {min}")),
        (None, Some(max)) => Some(format!("At most {max}")),
        (None, None) => None,
    }
}

fn in_range<T: PartialOrd + std::fmt::Display>(
    value: T,
    minimum: Option<T>,
    maximum: Option<T>,
) -> Result<(), String> {
    match (minimum, maximum) {
        (Some(min), Some(max)) if value < min || value > max => {
            Err(format!("Enter a value between {min} and {max}."))
        }
        (Some(min), None) if value < min => Err(format!("Enter {min} or more.")),
        (None, Some(max)) if value > max => Err(format!("Enter {max} or less.")),
        _ => Ok(()),
    }
}

/// One `@`, no whitespace, a domain with a dot: catches typos without rejecting unusual addresses.
fn is_email(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && !text.chars().any(char::is_whitespace)
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
}

/// RFC 3986: a scheme, a colon and something after it, without whitespace.
fn is_absolute_uri(text: &str) -> bool {
    let Some((scheme, rest)) = text.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !rest.is_empty()
        && !text.chars().any(char::is_whitespace)
}

fn is_date(text: &str) -> bool {
    text.len() == 10 && chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok()
}
