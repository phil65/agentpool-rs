use agentpool_core::services::agent::AgentSource;
use rune::{El, ScrollSpec, Tx, col, el, row, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Kit, Switch, TextArea,
    TextField, TextInput,
};
use rune_theme_opencode::icons;

use super::env_lines_field;
use crate::state::{AgentFormMode, AgentsTab, AppState};

pub(super) fn render_agents_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let tab_row = row()
        .key("agents-tabs")
        .gap(6.0)
        .child(
            Button::new(format!("Saved ({})", s.agent_profiles.profiles().len()))
                .variant(if s.agents_modal.tab == AgentsTab::Saved {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| app.agents_modal.tab = AgentsTab::Saved)
                .build(k),
        )
        .child(
            Button::new("ACP Registry")
                .variant(if s.agents_modal.tab == AgentsTab::Registry {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.agents_modal.tab = AgentsTab::Registry;
                    if app.registry_cache.is_none() && !app.agents_modal.registry_loading {
                        app.fetch_acp_registry(false);
                    }
                })
                .build(k),
        );

    let body = match s.agents_modal.tab {
        AgentsTab::Saved => {
            let mut saved = col().key("agents-saved").w_full().gap(10.0);
            let editing = s
                .agents_modal
                .editing_id
                .as_deref()
                .and_then(|id| s.agent_profiles.find(id));
            let mut cards = Vec::new();
            for (ix, p) in s.agent_profiles.profiles().iter().enumerate() {
                let pid_conn = p.id.clone();
                let pid_process = p.id.clone();
                let pid_edit = p.id.clone();
                let pid_del = p.id.clone();
                let is_editing = editing.is_some_and(|e| e.id == p.id);
                let process_running = s.connections.iter().any(|conn| {
                    conn.active_profile_id.as_deref() == Some(p.id.as_str())
                        && !conn.delegated
                        && (conn.is_connected() || conn.is_connecting() || conn.is_auth_required())
                });
                cards.push(
                    row()
                        .key(format!("prof-card-{ix}"))
                        .w_full()
                        .min_w(0.0)
                        .padding(8.0)
                        .center_y()
                        .gap(8.0)
                        .radius(k.radius.md)
                        .fill(k.c.layer_01)
                        .border(
                            1.0,
                            if is_editing {
                                k.c.border_focus
                            } else {
                                k.c.border_muted
                            },
                        )
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(
                                    row()
                                        .w_full()
                                        .min_w(0.0)
                                        .center_y()
                                        .gap(6.0)
                                        .child(
                                            text(p.name.clone())
                                                .key(format!("prof-name-{ix}"))
                                                .font(k.ty.small_medium)
                                                .color(k.c.text_base)
                                                .shrink()
                                                .min_w(0.0)
                                                .truncate(),
                                        )
                                        .child(
                                            Badge::new(match &p.source {
                                                AgentSource::Custom { .. } => "Local",
                                                AgentSource::Registry { .. } => "Registry",
                                                AgentSource::Remote { .. } => "Remote",
                                            })
                                            .variant(BadgeVariant::Subtle)
                                            .build(k),
                                        ),
                                )
                                .child(
                                    text(p.display_command())
                                        .key(format!("prof-command-{ix}"))
                                        .font(k.ty.mono)
                                        .color(k.c.text_muted)
                                        .w_full()
                                        .min_w(0.0)
                                        .truncate(),
                                ),
                        )
                        .child(
                            Button::new("Use")
                                .variant(ButtonVariant::Contrast)
                                .control_size(ControlSize::Regular)
                                .help("Switch to this agent and open a session if needed")
                                .on_press(move |app: &mut AppState| {
                                    app.connect_profile_by_id(&pid_conn);
                                    app.active_modal = None;
                                })
                                .build(k),
                        )
                        .child(
                            Button::new(if process_running { "Stop" } else { "Start" })
                                .variant(ButtonVariant::GhostMuted)
                                .control_size(ControlSize::Regular)
                                .help(if process_running {
                                    "Stop this agent process and close its open session handles"
                                } else {
                                    "Start this agent process without opening a session"
                                })
                                .on_press(move |app: &mut AppState| {
                                    if process_running {
                                        app.stop_agent_profile(&pid_process);
                                    } else {
                                        app.start_agent_profile(&pid_process);
                                    }
                                })
                                .build(k),
                        )
                        .child(
                            Button::new("Edit")
                                .variant(ButtonVariant::GhostMuted)
                                .control_size(ControlSize::Regular)
                                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                                    app.open_agent_profile_editor(&pid_edit);
                                    tx.scroll_into_view("agent-form");
                                })
                                .build(k),
                        )
                        .child(
                            Button::new("Delete")
                                .variant(ButtonVariant::GhostMuted)
                                .control_size(ControlSize::Regular)
                                .on_press(move |app: &mut AppState| {
                                    // Also deletes the profile's keyring entries.
                                    app.remove_agent_profile(&pid_del);
                                })
                                .build(k),
                        ),
                );
            }
            let temporary: Vec<_> = s
                .connections
                .iter()
                .filter(|conn| {
                    conn.active_profile_id.is_none()
                        && !conn.delegated
                        && (conn.last_connect_target.is_some() || s.connections.len() > 1)
                })
                .collect();
            if !temporary.is_empty() {
                cards.push(
                    text("Temporary connections")
                        .key("temporary-connections-label")
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                );
            }
            for conn in temporary {
                let id_use = conn.id;
                let id_stop = conn.id;
                let id_close = conn.id;
                let running =
                    conn.is_connected() || conn.is_connecting() || conn.is_auth_required();
                let mut card = row()
                    .key(format!("temporary-connection-{}", conn.id))
                    .w_full()
                    .padding(8.0)
                    .center_y()
                    .gap(8.0)
                    .radius(k.radius.md)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .child(
                        text(conn.display_name())
                            .grow(1.0)
                            .min_w(0.0)
                            .font(k.ty.small_medium)
                            .color(k.c.text_base)
                            .truncate(),
                    )
                    .child(
                        Button::new("Use")
                            .variant(ButtonVariant::Contrast)
                            .control_size(ControlSize::Regular)
                            .on_press(move |app: &mut AppState| {
                                app.switch_connection(id_use);
                                app.active_modal = None;
                            })
                            .build(k),
                    );
                if running {
                    card = card.child(
                        Button::new("Stop")
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Regular)
                            .help("Stop this connection and close its open session handles")
                            .on_press(move |app: &mut AppState| app.stop_connection(id_stop))
                            .build(k),
                    );
                } else if conn.last_connect_target.is_some() {
                    card = card.child(
                        Button::new("Start")
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Regular)
                            .help("Start this connection without opening a session")
                            .on_press(move |app: &mut AppState| app.start_connection(id_stop))
                            .build(k),
                    );
                }
                if s.connections.len() > 1 {
                    card = card.child(
                        Button::new("Remove")
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Regular)
                            .help("Close this connection and remove its tab")
                            .on_press(move |app: &mut AppState| app.close_connection(id_close))
                            .build(k),
                    );
                }
                cards.push(card);
            }

            let mode_row = row()
                .key("agent-form-mode")
                .gap(6.0)
                .child(
                    Button::new("Local stdio")
                        .variant(if s.agents_modal.form_mode == AgentFormMode::Local {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Outline
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| {
                            app.agents_modal.form_mode = AgentFormMode::Local;
                        })
                        .build(k),
                )
                .child(
                    Button::new("Remote WS / HTTP")
                        .variant(if s.agents_modal.form_mode == AgentFormMode::Remote {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Outline
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| {
                            app.agents_modal.form_mode = AgentFormMode::Remote;
                        })
                        .build(k),
                );

            let title = match editing {
                Some(p) => format!("Edit “{}”", p.name),
                None => "Add Agent Profile".to_string(),
            };
            let mut form = col()
                .key("agent-form")
                .w_full()
                .padding(10.0)
                .gap(8.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_muted)
                .child(
                    text(title)
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .truncate(),
                );
            if s.agents_modal.form_mode != AgentFormMode::Registry {
                form = form.child(mode_row);
            }
            form = form.child(
                TextField::new("Name", &s.agents_modal.name)
                    .placeholder("e.g. Claude Code (ACP)")
                    .on_edit(|app: &mut AppState| &mut app.agents_modal.name)
                    .build(k),
            );
            form = form.child(
                TextField::new("Icon path", &s.agents_modal.icon_path)
                    .placeholder("Optional local SVG or PNG; registry icon used by default")
                    .on_edit(|app: &mut AppState| &mut app.agents_modal.icon_path)
                    .build(k),
            );

            match s.agents_modal.form_mode {
                AgentFormMode::Local => {
                    form = form
                        .child(
                            TextField::new("Command", &s.agents_modal.command)
                                .placeholder("e.g. claude-agent-acp or uvx")
                                .on_edit(|app: &mut AppState| &mut app.agents_modal.command)
                                .build(k),
                        )
                        .child(
                            TextField::new("Args", &s.agents_modal.args)
                                .placeholder("Optional space-separated arguments")
                                .on_edit(|app: &mut AppState| &mut app.agents_modal.args)
                                .build(k),
                        )
                        .child(env_lines_field(s, k));
                }
                AgentFormMode::Registry => {
                    let registry_id = match editing.map(|p| &p.source) {
                        Some(AgentSource::Registry { registry_id, .. }) => registry_id.as_str(),
                        _ => "",
                    };
                    form = form
                        .child(
                            text(format!("From the ACP Registry: {registry_id}"))
                                .font(k.ty.small)
                                .color(k.c.text_muted)
                                .truncate(),
                        )
                        .child(env_lines_field(s, k));
                }
                AgentFormMode::Remote => {
                    form = form
                        .child(
                            TextField::new("URL", &s.agents_modal.url)
                                .placeholder("ws://localhost:8765/acp or https://host/acp")
                                .on_edit(|app: &mut AppState| &mut app.agents_modal.url)
                                .build(k),
                        )
                        .child(
                            TextField::new("Bearer token", &s.agents_modal.bearer_token)
                                .placeholder("Optional Authorization Bearer token")
                                .on_edit(|app: &mut AppState| &mut app.agents_modal.bearer_token)
                                .build(k),
                        )
                        .child(
                            col()
                                .w_full()
                                .gap(4.0)
                                .child(
                                    text("Headers (Header: Value, one per line)")
                                        .font(k.ty.small_medium)
                                        .color(k.c.text_base),
                                )
                                .child(
                                    TextArea::new(&s.agents_modal.headers)
                                        .width(None)
                                        .placeholder("X-Workspace: demo")
                                        .auto_grow(2, 4)
                                        .on_edit(|app: &mut AppState| &mut app.agents_modal.headers)
                                        .build(k),
                                ),
                        )
                        .child(
                            Switch::new(s.agents_modal.local_tools)
                                .label("Offer local files & shell (agentpool-local MCP)")
                                .on_toggle(|app: &mut AppState| {
                                    app.agents_modal.local_tools = !app.agents_modal.local_tools;
                                })
                                .build(k),
                        );
                    if s.agents_modal.local_tools {
                        form = form.child(
                            Switch::new(s.agents_modal.local_tools_trust_agent)
                                .label("Let the agent approve its own writes and commands")
                                .on_toggle(|app: &mut AppState| {
                                    app.agents_modal.local_tools_trust_agent =
                                        !app.agents_modal.local_tools_trust_agent;
                                })
                                .build(k),
                        );
                    }
                }
            }

            if let Some(err) = &s.agents_modal.form_error {
                form = form.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
            }
            let mut actions = row().gap(6.0).child(
                Button::new("Save profile")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::Regular)
                    .on_press(|app: &mut AppState| app.save_agent_profile_form())
                    .build(k),
            );
            if editing.is_some() {
                actions = actions.child(
                    Button::new("Cancel")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| app.cancel_agent_profile_edit())
                        .build(k),
                );
            }
            form = form.child(actions);
            // The profile being edited is above the list, where the Edit press can see it.
            if editing.is_some() {
                saved = saved.child(form);
                for card in cards {
                    saved = saved.child(card);
                }
                saved
            } else {
                for card in cards {
                    saved = saved.child(card);
                }
                saved.child(form)
            }
        }
        AgentsTab::Registry => {
            let mut reg = col().key("agents-registry").w_full().gap(8.0);
            reg = reg.child(
                row()
                    .w_full()
                    .gap(6.0)
                    .child(
                        el().grow(1.0).min_w(0.0).child(
                            TextInput::new(&s.agents_modal.registry_search)
                                .width(None)
                                .placeholder("Search Official ACP Registry…")
                                .on_edit(|app: &mut AppState| &mut app.agents_modal.registry_search)
                                .build(k),
                        ),
                    )
                    .child(
                        Button::new("Refresh")
                            .variant(ButtonVariant::Outline)
                            .control_size(ControlSize::Regular)
                            .icon(&icons::REFRESH)
                            .on_press(|app: &mut AppState| app.fetch_acp_registry(true))
                            .build(k),
                    ),
            );
            if s.agents_modal.registry_loading {
                reg = reg.child(
                    text("Loading ACP Registry…")
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                );
            } else if let Some(err) = &s.agents_modal.registry_error {
                reg = reg.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
            } else if let Some(index) = &s.registry_cache {
                let q = s
                    .agents_modal
                    .registry_search
                    .text
                    .trim()
                    .to_ascii_lowercase();
                for (ix, agent) in index.agents.iter().enumerate() {
                    if !q.is_empty()
                        && !agent.name.to_ascii_lowercase().contains(&q)
                        && !agent.description.to_ascii_lowercase().contains(&q)
                    {
                        continue;
                    }
                    let agent_clone = agent.clone();
                    reg = reg.child(
                        row()
                            .key(format!("reg-agent-{ix}"))
                            .w_full()
                            .padding(8.0)
                            .center_y()
                            .gap(8.0)
                            .radius(k.radius.md)
                            .fill(k.c.layer_01)
                            .border(1.0, k.c.border_muted)
                            .child(
                                col()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(2.0)
                                    .child(
                                        text(format!("{} v{}", agent.name, agent.version))
                                            .font(k.ty.small_medium)
                                            .color(k.c.text_base)
                                            .truncate(),
                                    )
                                    .child(
                                        text(agent.description.clone())
                                            .font(k.ty.small)
                                            .color(k.c.text_muted)
                                            .truncate(),
                                    ),
                            )
                            .child(
                                Button::new("Add")
                                    .variant(ButtonVariant::Outline)
                                    .control_size(ControlSize::Regular)
                                    .on_press(move |app: &mut AppState| {
                                        app.add_registry_agent_profile(&agent_clone);
                                    })
                                    .build(k),
                            ),
                    );
                }
            }
            reg
        }
    };

    Dialog::new("dialog-agents", "ACP Agents")
        .open(true)
        .width(640.0)
        .height(540.0)
        .body_scrollable(false)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .child(
            col()
                .key("setup-body")
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .gap(10.0)
                .child(tab_row)
                .child(body.grow(1.0).min_h(0.0).scroll(ScrollSpec {
                    stick_bottom: false,
                })),
        )
        .build(k, layer);
}
