//! Modal dialogs: Command Palette, Agent Picker, Agents Manager (+ ACP Registry),
//! Session Setup (+ MCP Registry), Application Settings, LLM Providers, and Skills Inspector.

mod agents;
mod palette;
mod picker;
mod providers;
mod settings;
mod setup;
mod skills;

use rune::{El, col, text};
use rune_kit::{Kit, TextArea};

use crate::state::{ActiveModal, AppState};

pub fn mount_active_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let Some(modal) = s.active_modal else {
        return;
    };
    match modal {
        ActiveModal::CommandPalette => palette::render_command_palette(s, k, layer),
        ActiveModal::AgentPicker => picker::render_agent_picker(s, k, layer),
        ActiveModal::AgentsManager => agents::render_agents_modal(s, k, layer),
        ActiveModal::SessionSetup => setup::render_setup_modal(s, k, layer),
        ActiveModal::Settings => settings::render_settings_modal(s, k, layer),
        ActiveModal::Providers => providers::render_providers_modal(s, k, layer),
        ActiveModal::SkillsInspector => skills::render_skills_modal(s, k, layer),
    }
}

/// The env var lines of the agent profile form (`KEY=VALUE`, one per line); values in the
/// keyring show masked.
pub(super) fn env_lines_field(s: &AppState, k: &Kit) -> El {
    col()
        .w_full()
        .gap(4.0)
        .child(
            text("Environment (KEY=VALUE, one per line)")
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
        .child(
            TextArea::new(&s.agents_modal.env)
                .width(None)
                .placeholder("ANTHROPIC_API_KEY=sk-…")
                .auto_grow(2, 4)
                .on_edit(|app: &mut AppState| &mut app.agents_modal.env)
                .build(k),
        )
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use crate::demo;

    #[test]
    fn selecting_another_agent_keeps_existing_connections_open() {
        let mut state = AppState::init();
        demo::scene_full(&mut state);
        assert!(state.connections[0].is_connected());
        assert!(state.connections[1].is_connected());

        state.active_modal = Some(ActiveModal::AgentPicker);
        state.select_picker_profile("remote-opencode");
        assert_eq!(state.connections.len(), 3);
        assert_eq!(
            state.active_connection().active_profile_id.as_deref(),
            Some("remote-opencode")
        );
        assert!(state.connections[0].is_connected());
        assert!(state.connections[1].is_connected());

        state.select_picker_profile("claude-acp");
        assert_eq!(state.active_connection_id, 1);
        assert_eq!(state.connections.len(), 3);
    }
}
