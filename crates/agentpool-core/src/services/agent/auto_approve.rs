//! Auto-approve ("yolo") startup flags for ACP Registry agents.
//!
//! Some ACP agents can skip their own permission prompts when started with a flag. This
//! catalog maps official ACP Registry agent ids to that flag, so a registry profile can offer
//! an "Auto-approve" switch without the user knowing each agent's spelling. Only startup CLI
//! flags belong here: ACP session modes and config options are set through the protocol.
//!
//! Source: the `data/yolo-modes.json` catalog of the `acp-agent` CLI
//! (<https://github.com/OpenInsightDev/acp-agent>, 2026-09), checked against the ids in the
//! official registry (`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`).

/// `(registry id, startup args)` pairs, sorted by id.
const AUTO_APPROVE_ARGS: &[(&str, &[&str])] = &[
    ("claude-acp", &["--dangerously-skip-permissions"]),
    ("codex-acp", &["--dangerously-skip-sandbox-and-permissions"]),
    ("cursor", &["--yolo"]),
    ("devin", &["--permission-mode", "bypass"]),
    ("dirac", &["--yolo"]),
    ("gemini", &["--yolo"]),
    ("github-copilot-cli", &["--yolo"]),
    ("grok-build", &["--always-approve"]),
    ("qwen-code", &["--yolo"]),
];

/// Startup args that enable auto-approve mode for the ACP Registry agent `registry_id`, if known.
pub fn auto_approve_args(registry_id: &str) -> Option<&'static [&'static str]> {
    AUTO_APPROVE_ARGS
        .binary_search_by(|(id, _)| id.cmp(&registry_id))
        .ok()
        .map(|ix| AUTO_APPROVE_ARGS[ix].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_sorted_and_resolves_known_agents() {
        assert!(
            AUTO_APPROVE_ARGS.windows(2).all(|w| w[0].0 < w[1].0),
            "keep AUTO_APPROVE_ARGS sorted for binary search"
        );
        assert_eq!(
            auto_approve_args("claude-acp"),
            Some(&["--dangerously-skip-permissions"][..])
        );
        assert_eq!(
            auto_approve_args("devin"),
            Some(&["--permission-mode", "bypass"][..])
        );
        assert_eq!(auto_approve_args("opencode"), None);
    }
}
