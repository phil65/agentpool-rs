//! UI-framework-agnostic composer autocomplete helpers.

use crate::services::agent::SlashCommandUi;

/// Return up to `limit` matching slash commands when `text` is an active `/prefix` query
/// (starts with `/` and contains no whitespace).
pub fn match_slash_commands(
    text: &str,
    available_commands: &[SlashCommandUi],
    limit: usize,
) -> Vec<SlashCommandUi> {
    let Some(rest) = text.strip_prefix('/') else {
        return Vec::new();
    };
    if rest.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    let needle = rest.to_ascii_lowercase();
    available_commands
        .iter()
        .filter(|cmd| {
            needle.is_empty()
                || cmd.name.to_ascii_lowercase().starts_with(&needle)
                || cmd.name.to_ascii_lowercase().contains(&needle)
        })
        .take(limit)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(name: &str) -> SlashCommandUi {
        SlashCommandUi {
            name: name.to_string(),
            description: String::new(),
            input_hint: None,
            is_skill: false,
            path: None,
        }
    }

    #[test]
    fn matches_slash_prefix_and_rejects_whitespace() {
        let cmds = vec![cmd("compact"), cmd("clear"), cmd("review")];
        assert_eq!(match_slash_commands("/", &cmds, 8).len(), 3);
        let c = match_slash_commands("/cl", &cmds, 8);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].name, "clear");
        assert!(match_slash_commands("/clear now", &cmds, 8).is_empty());
        assert!(match_slash_commands("hello", &cmds, 8).is_empty());
    }
}
