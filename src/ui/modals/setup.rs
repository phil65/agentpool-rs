use rune::{El, ScrollSpec, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, Switch, TextArea, TextField};

use crate::state::{AppState, McpAddMode, SetupTab};
use crate::ui::mcp_registry;

pub(super) fn render_setup_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let settings = s.settings_store.settings();
    let tab_row = row()
        .key("setup-tabs")
        .gap(6.0)
        .child(
            Button::new("Configured")
                .variant(if s.setup_modal.tab == SetupTab::Configured {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| app.setup_modal.tab = SetupTab::Configured)
                .build(k),
        )
        .child(
            Button::new("MCP Registry")
                .variant(if s.setup_modal.tab == SetupTab::Registry {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| app.open_mcp_registry_tab())
                .build(k),
        );

    let body = match s.setup_modal.tab {
        SetupTab::Configured => {
            let mut col_body = col()
                .key("setup-configured")
                .w_full()
                .gap(10.0)
                .child(
                    Switch::new(settings.workspace_mcp_enabled)
                        .label("Enable built-in agentpool-workspace MCP server")
                        .on_toggle(|app: &mut AppState| {
                            let st = app.settings_store.settings_mut();
                            st.workspace_mcp_enabled = !st.workspace_mcp_enabled;
                            app.sync_workspace_mcp_runtime();
                            app.persist_settings();
                        })
                        .build(k),
                )
                .child(
                    Switch::new(settings.workspace_mcp_allow_delegation)
                        .label("Allow cross-agent delegation (ask_agent)")
                        .on_toggle(|app: &mut AppState| {
                            let st = app.settings_store.settings_mut();
                            st.workspace_mcp_allow_delegation = !st.workspace_mcp_allow_delegation;
                            app.sync_workspace_mcp_runtime();
                            app.persist_settings();
                        })
                        .build(k),
                )
                .child({
                    let can_override = s.active_connection().capabilities.can_system_prompt_override;
                    let is_override = s.setup_modal.system_prompt_override;
                    let mut sp_col = col()
                        .gap(6.0)
                        .child(
                            text("Session System Prompt")
                                .font(k.ty.small_medium)
                                .color(k.c.text_base),
                        )
                        .child(
                            TextArea::new(&s.setup_modal.system_prompt)
                                .width(None)
                                .placeholder(if is_override && can_override {
                                    "Instructions replacing the agent's built-in system prompt…"
                                } else {
                                    "Optional instructions appended to new sessions…"
                                })
                                .auto_grow(2, 4)
                                .on_edit(|app: &mut AppState| &mut app.setup_modal.system_prompt)
                                .build(k),
                        )
                        .child(
                            Switch::new(is_override)
                                .label("Replace agent's built-in system prompt (override)")
                                .disabled(!can_override)
                                .on_toggle(|app: &mut AppState| {
                                    app.setup_modal.system_prompt_override =
                                        !app.setup_modal.system_prompt_override;
                                })
                                .build(k),
                        );
                    if !can_override {
                        sp_col = sp_col.child(
                            text("Active agent only supports append mode (session.systemPrompt.mode.override not advertised).")
                                .font(k.ty.small)
                                .color(k.c.text_faint)
                                .wrap(),
                        );
                    }
                    sp_col
                });

            for (ix, preset) in settings.mcp_server_presets.iter().enumerate() {
                col_body = col_body.child(
                    row()
                        .key(format!("mcp-preset-{ix}"))
                        .w_full()
                        .padding(8.0)
                        .center_y()
                        .gap(8.0)
                        .radius(k.radius.md)
                        .fill(k.c.layer_01)
                        .border(1.0, k.c.border_muted)
                        .child(
                            Switch::new(preset.enabled)
                                .label(preset.name())
                                .on_toggle(move |app: &mut AppState| {
                                    app.toggle_mcp_preset(ix);
                                })
                                .build(k),
                        )
                        .child(spacer())
                        .child(
                            Button::new("Remove")
                                .variant(ButtonVariant::GhostMuted)
                                .control_size(ControlSize::Regular)
                                .on_press(move |app: &mut AppState| {
                                    // Also deletes the preset's keyring entries.
                                    app.remove_mcp_preset(ix);
                                })
                                .build(k),
                        ),
                );
            }

            let mode_row = row()
                .gap(6.0)
                .child(
                    Button::new("Stdio")
                        .variant(if s.setup_modal.mcp_mode == McpAddMode::Stdio {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Outline
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| app.setup_modal.mcp_mode = McpAddMode::Stdio)
                        .build(k),
                )
                .child(
                    Button::new("HTTP")
                        .variant(if s.setup_modal.mcp_mode == McpAddMode::Http {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Outline
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| app.setup_modal.mcp_mode = McpAddMode::Http)
                        .build(k),
                )
                .child(
                    Button::new("MCP-over-ACP")
                        .variant(if s.setup_modal.mcp_mode == McpAddMode::Acp {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Outline
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| app.setup_modal.mcp_mode = McpAddMode::Acp)
                        .build(k),
                );

            let add_box = col()
                .key("mcp-add-box")
                .w_full()
                .padding(10.0)
                .gap(8.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_muted)
                .child(
                    text("Add MCP Server")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(mode_row)
                .child(
                    TextField::new("Name", &s.setup_modal.mcp_name)
                        .placeholder("e.g. filesystem")
                        .on_edit(|app: &mut AppState| &mut app.setup_modal.mcp_name)
                        .build(k),
                )
                .child(
                    TextField::new("Command or URL", &s.setup_modal.mcp_command_or_url)
                        .placeholder("npx or https://mcp.example.com")
                        .on_edit(|app: &mut AppState| &mut app.setup_modal.mcp_command_or_url)
                        .build(k),
                )
                .child(
                    TextField::new("Args", &s.setup_modal.mcp_args)
                        .placeholder("-y @modelcontextprotocol/server-filesystem .")
                        .on_edit(|app: &mut AppState| &mut app.setup_modal.mcp_args)
                        .build(k),
                )
                .child(
                    Button::new("Add MCP Server")
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| app.add_mcp_preset_from_form())
                        .build(k),
                );

            col_body.child(add_box)
        }
        SetupTab::Registry => mcp_registry::render_registry_tab(s, k),
    };

    let registry = s.setup_modal.tab == SetupTab::Registry;
    Dialog::new("dialog-setup", "Session Context & MCP Servers")
        .open(true)
        .width(720.0)
        .height(620.0)
        .body_padded(true)
        .body_scrollable(false)
        .click_outside(true)
        .on_close(|app: &mut AppState| {
            let sp = app.setup_modal.system_prompt.text.trim().to_string();
            app.session_setup.system_prompt = (!sp.is_empty()).then_some(sp);
            app.session_setup.system_prompt_mode = if app.setup_modal.system_prompt_override {
                agentpool_core::services::agent::SystemPromptModeUi::Override
            } else {
                agentpool_core::services::agent::SystemPromptModeUi::Append
            };
            app.active_modal = None;
        })
        .child(
            col()
                .key("setup-body")
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .gap(10.0)
                .child(tab_row)
                .child(if registry {
                    body.grow(1.0).min_h(0.0)
                } else {
                    body.grow(1.0).min_h(0.0).scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                }),
        )
        .build(k, layer);
}
