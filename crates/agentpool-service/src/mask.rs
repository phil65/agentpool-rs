//! What a caller can see of values we supplied from the keyring.
//! One server process shares agents, logs and scripts between clients. A script can mix
//! several agents' answers and outlive their processes, so keep old values until exit.

use std::sync::RwLock;

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};

static VALUES: RwLock<Vec<String>> = RwLock::new(Vec::new());
const MARK: &str = "[keyring]";

pub(crate) fn remember(secret: &str) {
    if secret.is_empty() {
        return;
    }
    let mut values = VALUES.write().expect("masked values");
    if values.iter().any(|v| v == secret) {
        return;
    }
    values.push(secret.to_owned());
    // Text may include quoted JSON, e.g. an agent quoting a request in an error.
    let quoted = json_string(secret);
    if quoted != secret {
        values.push(quoted);
    }
    // A longer value can contain a shorter one.
    values.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
}

fn json_string(s: &str) -> String {
    let quoted = serde_json::to_string(s).expect("JSON string");
    quoted[1..quoted.len() - 1].to_owned()
}

fn replace(text: &mut String, values: &[String]) {
    for value in values {
        if !text.contains(value) {
            continue;
        }
        // The same reply can cross several boundaries. Never expand an existing marker.
        if MARK.contains(value) && text.contains(MARK) {
            *text = text
                .split(MARK)
                .map(|part| part.replace(value, MARK))
                .collect::<Vec<_>>()
                .join(MARK);
        } else {
            *text = text.replace(value, MARK);
        }
    }
}

fn visit(data: &mut Value, values: &[String]) {
    match data {
        Value::String(s) => replace(s, values),
        Value::Array(items) => items.iter_mut().for_each(|item| visit(item, values)),
        Value::Object(map) => {
            if map.keys().any(|key| values.iter().any(|v| key.contains(v))) {
                for (mut key, value) in std::mem::take(map) {
                    replace(&mut key, values);
                    map.insert(key, value);
                }
            }
            map.values_mut().for_each(|item| visit(item, values));
        }
        _ => {}
    }
}

pub fn value(data: &mut Value) {
    let values = VALUES.read().expect("masked values");
    if !values.is_empty() {
        visit(data, &values);
    }
}

/// Only an unchanged value at its original path can stand for a secret. Never
/// substitute a marker copied to another field, or one in a newly written string.
pub(crate) fn restore(original: &Value, shown: &Value, returned: &mut Value) {
    if original == shown {
        return;
    }
    if returned == shown {
        returned.clone_from(original);
        return;
    }
    match (original, shown, returned) {
        (Value::Object(before), Value::Object(view), Value::Object(after)) => {
            for (key, old) in before {
                let mut visible = key.clone();
                replace(&mut visible, &VALUES.read().expect("masked values"));
                if let Some(masked) = view.get(&visible)
                    && let Some(new) = after.get_mut(&visible)
                {
                    restore(old, masked, new);
                    if visible != *key
                        && let Some(value) = after.remove(&visible)
                    {
                        after.insert(key.clone(), value);
                    }
                }
            }
        }
        (Value::Array(before), Value::Array(view), Value::Array(after)) => {
            for ((old, masked), new) in before.iter().zip(view).zip(after) {
                restore(old, masked, new);
            }
        }
        _ => {}
    }
}

/// Mask the displayed copy before the ACP tools account for their byte limits.
/// Most messages need only the ordinary serialization.
pub(crate) fn raw(message: &Value) -> serde_json::Result<Box<RawValue>> {
    let json = to_raw_value(message)?;
    let values = VALUES.read().expect("masked values");
    if !values.iter().any(|v| json.get().contains(v)) {
        return Ok(json);
    }
    let mut copy = message.clone();
    visit(&mut copy, &values);
    to_raw_value(&copy)
}

pub fn text(text: &mut String) {
    mask_text(text, &VALUES.read().expect("masked values"));
}

fn mask_text(text: &mut String, values: &[String]) {
    if !values.iter().any(|v| text.contains(v)) {
        return;
    }
    // Many tools return JSON as text. Keep its quoting and numbers valid even when
    // a credential contains quotes or consists only of digits.
    if values.iter().any(|v| text.trim() == v) {
        *text = MARK.to_owned();
    } else if text.trim_start().starts_with(['{', '['])
        && let Ok(mut data) = serde_json::from_str::<Value>(text)
    {
        visit(&mut data, values);
        *text = data.to_string();
    } else {
        replace(text, values);
    }
}

pub fn result(mut result: CallToolResult) -> CallToolResult {
    for block in &mut result.content {
        if let ContentBlock::Text(content) = block {
            text(&mut content.text);
        }
    }
    if let Some(data) = &mut result.structured_content {
        value(data);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_can_change_a_sibling_without_replacing_a_secret() {
        let secret = "prompt-program-secret-927";
        remember(secret);
        let original = serde_json::json!({"meta":[{"token":secret,"n":1}],"prompt":"hello"});
        let mut shown = original.clone();
        value(&mut shown);
        assert_eq!(shown["meta"][0]["token"], MARK);
        let mut returned = shown.clone();
        returned["meta"][0]["n"] = 2.into();
        returned["prompt"] = MARK.into();
        restore(&original, &shown, &mut returned);
        assert_eq!(returned["meta"][0]["token"], secret);
        assert_eq!(returned["meta"][0]["n"], 2);
        assert_eq!(returned["prompt"], MARK);
    }

    #[test]
    fn credentials_can_be_json_or_part_of_the_marker() {
        let json = r#"{"private":"example"}"#.to_owned();
        let values = [json.clone(), "key".to_owned()];
        let mut answer = json;
        mask_text(&mut answer, &values);
        assert_eq!(answer, MARK);
        answer.push_str(" and key");
        mask_text(&mut answer, &values);
        assert_eq!(answer, "[keyring] and [keyring]");
    }
}
