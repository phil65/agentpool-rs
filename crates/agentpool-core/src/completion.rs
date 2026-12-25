//! UI-framework-agnostic composer autocomplete helpers.

use crate::services::agent::SlashCommandUi;

/// Return up to `limit` matching slash commands when `text` is an active `/prefix` query
/// (starts with `/` and contains no whitespace): the command with exactly that name first, then
/// those that start with it, then those that contain it.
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
    let mut matches: Vec<_> = available_commands
        .iter()
        .filter_map(|cmd| {
            let pos = cmd.name.to_ascii_lowercase().find(&needle)?;
            let rank = match pos {
                0 if cmd.name.len() == needle.len() => 0,
                0 => 1,
                _ => 2,
            };
            Some((rank, cmd))
        })
        .collect();
    matches.sort_by_key(|(rank, _)| *rank);
    matches
        .into_iter()
        .take(limit)
        .map(|(_, cmd)| cmd.clone())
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

    #[test]
    fn exact_and_leading_matches_come_first() {
        let mut names: Vec<String> = (1..=9).map(|n| format!("mcp__srv{n}__plan")).collect();
        names.extend(["planner".into(), "plan".into()]);
        let cmds: Vec<_> = names.iter().map(|n| cmd(n)).collect();
        let matches = match_slash_commands("/Plan", &cmds, 4);
        let found: Vec<&str> = matches.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            found,
            ["plan", "planner", "mcp__srv1__plan", "mcp__srv2__plan"]
        );
        // Without a text the agent's order stays.
        assert_eq!(match_slash_commands("/", &cmds, 1)[0].name, names[0]);
    }
}
