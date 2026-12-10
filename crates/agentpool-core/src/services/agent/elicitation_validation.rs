//! GPUI-free checks of form elicitation answers against the ACP v2 schema constraints
//! (`minLength` / `maxLength` / `format`, `minimum` / `maximum`, `minItems` / `maxItems`).
//!
//! The UI runs these before a form can be submitted, so an agent never receives an answer
//! its own schema rejects, and a malformed number is reported instead of silently dropped.

use super::messages::{ElicitationFieldKind, ElicitationValue, TextFormat};

/// Parse a freeform answer (text, integer or number field) and check it against the field's
/// constraints. `Err` is a message for the user.
pub fn parse_freeform(kind: &ElicitationFieldKind, raw: &str) -> Result<ElicitationValue, String> {
    match kind {
        ElicitationFieldKind::Text {
            min_length,
            max_length,
            format,
            ..
        } => {
            let len = raw.chars().count();
            if let Some(min) = min_length
                && len < *min as usize
            {
                return Err(format!("Enter at least {min} characters."));
            }
            if let Some(max) = max_length
                && len > *max as usize
            {
                return Err(format!("Enter at most {max} characters ({len} entered)."));
            }
            if let Some(format) = format {
                check_text_format(format, raw)?;
            }
            Ok(ElicitationValue::String(raw.to_string()))
        }
        ElicitationFieldKind::Integer {
            minimum, maximum, ..
        } => {
            let value = raw
                .trim()
                .parse::<i64>()
                .map_err(|_| "Enter a whole number, e.g. 42.".to_string())?;
            check_range(value, *minimum, *maximum)?;
            Ok(ElicitationValue::Integer(value))
        }
        ElicitationFieldKind::Number {
            minimum, maximum, ..
        } => {
            let value = raw
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| "Enter a number, e.g. 3.5.".to_string())?;
            check_range(value, *minimum, *maximum)?;
            Ok(ElicitationValue::Number(value))
        }
        ElicitationFieldKind::Boolean { .. }
        | ElicitationFieldKind::SingleSelect { .. }
        | ElicitationFieldKind::MultiSelect { .. } => {
            Err("This field is answered by choosing an option.".to_string())
        }
    }
}

/// Check how many options a multi-select answer picked (`minItems` / `maxItems`).
pub fn check_choice_count(kind: &ElicitationFieldKind, count: usize) -> Result<(), String> {
    let ElicitationFieldKind::MultiSelect {
        min_items,
        max_items,
        ..
    } = kind
    else {
        return Ok(());
    };
    if let Some(min) = min_items
        && (count as u64) < *min
    {
        return Err(format!("Pick at least {min}."));
    }
    if let Some(max) = max_items
        && (count as u64) > *max
    {
        return Err(format!("Pick at most {max} ({count} picked)."));
    }
    Ok(())
}

/// A short description of the field's constraints for display next to it, e.g.
/// "Between 1 and 10" or "Up to 200 characters · Email address".
pub fn constraint_hint(kind: &ElicitationFieldKind) -> Option<String> {
    let parts: Vec<String> = match kind {
        ElicitationFieldKind::Text {
            min_length,
            max_length,
            format,
            ..
        } => {
            let mut parts = Vec::new();
            if let Some(length) = describe_bounds(*min_length, *max_length, "characters") {
                parts.push(length);
            }
            match format {
                Some(TextFormat::Email) => parts.push("Email address".into()),
                Some(TextFormat::Uri) => parts.push("URL, e.g. https://example.com".into()),
                Some(TextFormat::Date) => parts.push("Date (YYYY-MM-DD)".into()),
                Some(TextFormat::DateTime) => parts.push("Date and time".into()),
                Some(TextFormat::Other(_)) | None => {}
            }
            parts
        }
        ElicitationFieldKind::Integer {
            minimum, maximum, ..
        } => {
            let mut parts = vec!["Whole number".to_string()];
            parts.extend(describe_range(*minimum, *maximum));
            parts
        }
        ElicitationFieldKind::Number {
            minimum, maximum, ..
        } => describe_range(*minimum, *maximum).into_iter().collect(),
        ElicitationFieldKind::MultiSelect {
            min_items,
            max_items,
            ..
        } => match (min_items, max_items) {
            (Some(min), Some(max)) if min == max => vec![format!("Pick {min}")],
            (Some(min), Some(max)) => vec![format!("Pick {min} to {max}")],
            (Some(min), None) => vec![format!("Pick at least {min}")],
            (None, Some(max)) => vec![format!("Pick up to {max}")],
            (None, None) => Vec::new(),
        },
        ElicitationFieldKind::Boolean { .. } | ElicitationFieldKind::SingleSelect { .. } => {
            Vec::new()
        }
    };
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Example input for a text field with a `format`, used as placeholder.
pub fn format_placeholder(format: &TextFormat) -> Option<&'static str> {
    match format {
        TextFormat::Email => Some("name@example.com"),
        TextFormat::Uri => Some("https://example.com"),
        TextFormat::Date => Some("2026-01-31"),
        TextFormat::DateTime => Some("2026-01-31T14:00:00+01:00"),
        TextFormat::Other(_) => None,
    }
}

fn check_range<T: PartialOrd + std::fmt::Display + Copy>(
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

fn describe_range<T: std::fmt::Display>(minimum: Option<T>, maximum: Option<T>) -> Option<String> {
    match (minimum, maximum) {
        (Some(min), Some(max)) => Some(format!("Between {min} and {max}")),
        (Some(min), None) => Some(format!("At least {min}")),
        (None, Some(max)) => Some(format!("At most {max}")),
        (None, None) => None,
    }
}

fn describe_bounds(min: Option<u32>, max: Option<u32>, unit: &str) -> Option<String> {
    match (min, max) {
        (Some(min), Some(max)) if min == max => Some(format!("Exactly {min} {unit}")),
        (Some(min), Some(max)) => Some(format!("{min}–{max} {unit}")),
        (Some(min), None) => Some(format!("At least {min} {unit}")),
        (None, Some(max)) => Some(format!("Up to {max} {unit}")),
        (None, None) => None,
    }
}

fn check_text_format(format: &TextFormat, raw: &str) -> Result<(), String> {
    let ok = match format {
        TextFormat::Email => is_email(raw),
        TextFormat::Uri => is_absolute_uri(raw),
        TextFormat::Date => is_date(raw),
        TextFormat::DateTime => chrono::DateTime::parse_from_rfc3339(raw).is_ok(),
        // Unknown formats are annotations (ACP v2: "SHOULD treat it as an annotation").
        TextFormat::Other(_) => true,
    };
    if ok {
        return Ok(());
    }
    Err(match format {
        TextFormat::Email => "Enter an email address, e.g. name@example.com.".into(),
        TextFormat::Uri => {
            "Enter a full URL including its scheme, e.g. https://example.com.".into()
        }
        TextFormat::Date => "Enter a date as YYYY-MM-DD, e.g. 2026-01-31.".into(),
        TextFormat::DateTime => {
            "Enter a date and time with time zone, e.g. 2026-01-31T14:00:00+01:00.".into()
        }
        TextFormat::Other(_) => unreachable!("unknown formats always pass"),
    })
}

/// A pragmatic email check (one `@`, no whitespace, a dotted domain): it catches typos and
/// pasted garbage without rejecting unusual but valid addresses.
fn is_email(raw: &str) -> bool {
    let Some((local, domain)) = raw.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && !raw.chars().any(char::is_whitespace)
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
}

/// RFC 3986 absolute URI: `scheme ":" rest`, scheme = ALPHA *(ALPHA / DIGIT / "+" / "-" / "."),
/// non-empty rest, no whitespace.
fn is_absolute_uri(raw: &str) -> bool {
    let Some((scheme, rest)) = raw.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !rest.is_empty()
        && !raw.chars().any(char::is_whitespace)
}

fn is_date(raw: &str) -> bool {
    raw.len() == 10 && chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(
        min: Option<u32>,
        max: Option<u32>,
        format: Option<TextFormat>,
    ) -> ElicitationFieldKind {
        ElicitationFieldKind::Text {
            default: None,
            min_length: min,
            max_length: max,
            format,
        }
    }

    #[test]
    fn numbers_are_parsed_or_rejected_not_dropped() {
        let int = ElicitationFieldKind::Integer {
            default: None,
            minimum: Some(1),
            maximum: Some(10),
        };
        assert_eq!(
            parse_freeform(&int, " 7 "),
            Ok(ElicitationValue::Integer(7))
        );
        assert!(
            parse_freeform(&int, "abc")
                .unwrap_err()
                .contains("whole number")
        );
        assert!(
            parse_freeform(&int, "2.5")
                .unwrap_err()
                .contains("whole number")
        );
        assert_eq!(
            parse_freeform(&int, "11"),
            Err("Enter a value between 1 and 10.".into())
        );

        let num = ElicitationFieldKind::Number {
            default: None,
            minimum: Some(0.5),
            maximum: None,
        };
        assert_eq!(
            parse_freeform(&num, "2.5"),
            Ok(ElicitationValue::Number(2.5))
        );
        assert_eq!(
            parse_freeform(&num, "0.1"),
            Err("Enter 0.5 or more.".into())
        );
        assert!(parse_freeform(&num, "NaN").is_err());
        assert!(parse_freeform(&num, "inf").is_err());
    }

    #[test]
    fn text_length_and_formats() {
        let len = text(Some(2), Some(4), None);
        assert!(parse_freeform(&len, "a").is_err());
        assert_eq!(
            parse_freeform(&len, "äöü"),
            Ok(ElicitationValue::String("äöü".into()))
        );
        assert!(
            parse_freeform(&len, "abcde")
                .unwrap_err()
                .contains("(5 entered)")
        );

        let email = text(None, None, Some(TextFormat::Email));
        assert!(parse_freeform(&email, "ada@example.com").is_ok());
        for bad in [
            "ada",
            "ada@",
            "@example.com",
            "ada@example",
            "a b@example.com",
            "a@b@c.de",
        ] {
            assert!(parse_freeform(&email, bad).is_err(), "{bad}");
        }

        let uri = text(None, None, Some(TextFormat::Uri));
        assert!(parse_freeform(&uri, "https://example.com/x?y=1").is_ok());
        assert!(parse_freeform(&uri, "mailto:ada@example.com").is_ok());
        for bad in ["example.com", "https:", "1http://x", "http://exa mple.com"] {
            assert!(parse_freeform(&uri, bad).is_err(), "{bad}");
        }

        let date = text(None, None, Some(TextFormat::Date));
        assert!(parse_freeform(&date, "2026-02-28").is_ok());
        for bad in [
            "2026-02-30",
            "2026-2-3",
            "31.01.2026",
            "2026-01-31T00:00:00Z",
        ] {
            assert!(parse_freeform(&date, bad).is_err(), "{bad}");
        }

        let date_time = text(None, None, Some(TextFormat::DateTime));
        assert!(parse_freeform(&date_time, "2026-01-31T14:00:00+01:00").is_ok());
        assert!(parse_freeform(&date_time, "2026-01-31T14:00:00Z").is_ok());
        assert!(parse_freeform(&date_time, "2026-01-31 14:00").is_err());

        // Unknown formats are annotations only.
        let other = text(None, None, Some(TextFormat::Other("hostname".into())));
        assert!(parse_freeform(&other, "anything goes").is_ok());
    }

    #[test]
    fn multi_select_item_counts() {
        let kind = ElicitationFieldKind::MultiSelect {
            options: vec![],
            defaults: vec![],
            min_items: Some(1),
            max_items: Some(2),
        };
        assert_eq!(check_choice_count(&kind, 0), Err("Pick at least 1.".into()));
        assert_eq!(check_choice_count(&kind, 2), Ok(()));
        assert_eq!(
            check_choice_count(&kind, 3),
            Err("Pick at most 2 (3 picked).".into())
        );
    }

    #[test]
    fn hints_describe_the_constraints() {
        assert_eq!(
            constraint_hint(&text(None, Some(200), Some(TextFormat::Email))).as_deref(),
            Some("Up to 200 characters · Email address")
        );
        assert_eq!(constraint_hint(&text(None, None, None)), None);
        assert_eq!(
            constraint_hint(&ElicitationFieldKind::Integer {
                default: None,
                minimum: Some(1),
                maximum: Some(10),
            })
            .as_deref(),
            Some("Whole number · Between 1 and 10")
        );
        assert_eq!(
            constraint_hint(&ElicitationFieldKind::Number {
                default: None,
                minimum: None,
                maximum: Some(2.5),
            })
            .as_deref(),
            Some("At most 2.5")
        );
        assert_eq!(
            constraint_hint(&ElicitationFieldKind::MultiSelect {
                options: vec![],
                defaults: vec![],
                min_items: Some(2),
                max_items: Some(2),
            })
            .as_deref(),
            Some("Pick 2")
        );
    }
}
