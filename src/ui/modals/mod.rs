//! Modal dialogs: Command Palette, Agent Picker, Agents Manager (+ ACP Registry, shared server, hooks),
//! Session Setup (+ MCP Registry), Application Settings, LLM Providers, Skills Inspector, and a form
//! from a JSON Schema.

mod agents;
mod form;
mod hooks;
mod palette;
mod picker;
mod providers;
mod settings;
mod setup;
mod shared_server;
mod skills;

use agentpool_core::activity::format_duration;
use rune::{El, col, row, text};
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
        ActiveModal::Form => form::render_form_modal(s, k, layer),
    }
}

/// An entry of a list in a dialog.
fn card(k: &Kit) -> El {
    row()
        .w_full()
        .min_w(0.0)
        .padding(8.0)
        .center_y()
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
}

fn note(note: &str, k: &Kit) -> El {
    text(note.to_owned())
        .key("modal-note")
        .font(k.ty.small)
        .color(k.c.text_muted)
        .w_full()
        .px(8.0)
        .wrap()
}

/// Why something here did not work.
fn error(error: &str, k: &Kit) -> El {
    note(error, k).key("modal-error").color(k.c.danger.fg)
}

fn duration(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format_duration(seconds * 1000)
    }
}

/// How long ago something was, which need not be exact.
fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s ago"),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

/// Its name in the app, if it still has it.
fn agent_name(s: &AppState, id: &str) -> String {
    let profile = s.agent_profiles.find(id);
    profile.map_or_else(|| id.to_owned(), |profile| profile.name.clone())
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
