//! Modal dialogs: Command Palette, Agents Manager (+ ACP Registry), Session Setup (+ MCP Registry),
//! Application Settings, LLM Providers, and Skills Inspector.

use agentpool_core::{
    services::agent::{AgentSource, ConfigCategoryUi, ConfigOptionKindUi},
    settings::{
        DEFAULT_STT_ENDPOINT, DEFAULT_STT_MODEL, FontScale, GROQ_STT_ENDPOINT, GROQ_STT_MODEL,
        LOCAL_WHISPER_ENDPOINT, SessionGrouping, SpeechBackend, ThemePreference,
    },
    thread::{ExportFormat, InspectableSkillSource, merge_skills_for_inspector},
};
use rune::{Cursor, El, ScrollSpec, SurfaceFit, Tx, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Dialog, Kit, Switch, TextArea,
    TextField, TextInput,
};
use rune_theme_opencode::icons;

use crate::state::{
    ActiveModal, AgentFormMode, AgentsTab, AppState, InspectorTab, McpAddMode, SetupTab,
};

pub fn mount_active_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let Some(modal) = s.active_modal else {
        return;
    };
    match modal {
        ActiveModal::CommandPalette => render_command_palette(s, k, layer),
        ActiveModal::AgentPicker => render_agent_picker(s, k, layer),
        ActiveModal::AgentsManager => render_agents_modal(s, k, layer),
        ActiveModal::SessionSetup => render_setup_modal(s, k, layer),
        ActiveModal::Settings => render_settings_modal(s, k, layer),
        ActiveModal::Providers => render_providers_modal(s, k, layer),
        ActiveModal::SkillsInspector => render_skills_modal(s, k, layer),
    }
}

fn render_agent_picker(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let active = s.active_connection();
    let query = s.agent_picker_query.text.trim().to_ascii_lowercase();
    let mut agent_list = col().key("picker-agent-list").w(44.0).gap(4.0);
    for profile in s.agent_profiles.profiles() {
        let id = profile.id.clone();
        let selected = active.active_profile_id.as_deref() == Some(id.as_str());
        let logo = if let Some(image) = s.agent_picker_icons.get(&profile.id) {
            el().key(format!("picker-logo-{}", profile.id))
                .size(20.0, 20.0)
                .pixels_fit(image.pixels(), SurfaceFit::Fit)
        } else {
            el().key(format!("picker-logo-{}", profile.id))
                .size(20.0, 20.0)
                .center()
                .child(
                    text(profile.name.chars().next().unwrap_or('?').to_string())
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                )
        };
        agent_list = agent_list.child(
            el().key(format!("picker-agent-{}", profile.id))
                .size(40.0, 40.0)
                .center()
                .radius(k.radius.md)
                .fill(if selected { k.c.layer_03 } else { k.c.layer_01 })
                .cursor(Cursor::Pointer)
                .tab_index(0)
                .help(format!("Use {}", profile.name))
                .on_press(move |app: &mut AppState| app.select_picker_profile(&id))
                .child(logo),
        );
    }
    let rail = col()
        .key("picker-agents")
        .w(44.0)
        .h_full()
        .gap(8.0)
        .child(agent_list.grow(1.0).min_h(0.0).scroll(ScrollSpec {
            stick_bottom: false,
        }))
        .child(
            Button::new("+")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .help("Manage agents")
                .on_press(|app: &mut AppState| app.open_agents_modal())
                .build(k)
                .key("picker-manage"),
        );

    let mut models = col().key("picker-models").w_full().gap(4.0);
    if active.is_connected() {
        let mut count = 0;
        let session_options = active.active_session().thread.config_options();
        let options = if session_options
            .iter()
            .any(|o| o.category == ConfigCategoryUi::Model)
        {
            session_options
        } else {
            &active.pre_session_options
        };
        for opt in options {
            if opt.category != ConfigCategoryUi::Model {
                continue;
            }
            let ConfigOptionKindUi::Select {
                current_value,
                options,
            } = &opt.kind
            else {
                continue;
            };
            for choice in options {
                if !query.is_empty()
                    && !choice.name.to_ascii_lowercase().contains(&query)
                    && !choice.value.to_ascii_lowercase().contains(&query)
                {
                    continue;
                }
                count += 1;
                let id = opt.id.clone();
                let value = choice.value.clone();
                let selected = &choice.value == current_value;
                let short_name = if choice.name.chars().count() > 40 {
                    format!("{}…", choice.name.chars().take(39).collect::<String>())
                } else {
                    choice.name.clone()
                };
                let label = if selected {
                    format!("✓  {short_name}")
                } else {
                    short_name
                };
                models = models.child(
                    Button::new(label)
                        .variant(if selected {
                            ButtonVariant::Neutral
                        } else {
                            ButtonVariant::Ghost
                        })
                        .control_size(ControlSize::Regular)
                        .help(choice.name.clone())
                        .on_press(move |app: &mut AppState| {
                            app.choose_picker_model(id.clone(), value.clone());
                        })
                        .build(k)
                        .key(format!("picker-model-{}-{}", opt.id, choice.value)),
                );
            }
        }
        if count == 0 {
            models = models.child(
                text(
                    if !active.pre_session_options_loaded && active.active_session_id.is_none() {
                        "Loading models…"
                    } else if query.is_empty() {
                        "This agent has not offered a model selector."
                    } else {
                        "No matching models."
                    },
                )
                .font(k.ty.small)
                .color(k.c.text_muted),
            );
        }
    } else {
        models = models.child(
            text(if active.is_connecting() {
                "Connecting and loading models…"
            } else {
                "Choose an agent to load its models."
            })
            .font(k.ty.small)
            .color(k.c.text_muted),
        );
    }

    Dialog::new("dialog-agent-picker", "Agent and model")
        .open(true)
        .width(600.0)
        .height(360.0)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .child(
            row()
                .key("picker-body")
                .w_full()
                .h_full()
                .gap(16.0)
                .child(rail)
                .child(
                    col()
                        .key("picker-right")
                        .grow(1.0)
                        .min_w(0.0)
                        .h_full()
                        .min_h(0.0)
                        .gap(10.0)
                        .child(
                            row()
                                .key("picker-agent-header")
                                .w_full()
                                .center_y()
                                .gap(8.0)
                                .child(
                                    text(active.display_name())
                                        .font(k.ty.ui_medium)
                                        .color(k.c.text_base)
                                        .truncate()
                                        .grow(1.0)
                                        .min_w(0.0),
                                )
                                .child(
                                    if active.is_connected()
                                        && active.capabilities.can_llm_providers
                                    {
                                        Button::new("Providers")
                                            .variant(ButtonVariant::Outline)
                                            .control_size(ControlSize::Regular)
                                            .icon(&icons::PROVIDERS)
                                            .help("Configure API providers for this agent")
                                            .on_press(|app: &mut AppState| {
                                                app.active_modal = Some(ActiveModal::Providers);
                                            })
                                            .build(k)
                                            .key("picker-providers")
                                    } else {
                                        el().key("picker-providers-unavailable")
                                    },
                                ),
                        )
                        .child(
                            TextInput::new(&s.agent_picker_query)
                                .width(None)
                                .placeholder("Search models…")
                                .on_edit(|app: &mut AppState| &mut app.agent_picker_query)
                                .build(k),
                        )
                        .child(models.grow(1.0).min_h(0.0).scroll(ScrollSpec {
                            stick_bottom: false,
                        }))
                        .child(
                            Button::new(if active.active_session_id.is_none() {
                                "Start with default model"
                            } else {
                                "New session with selected model"
                            })
                            .variant(ButtonVariant::Outline)
                            .control_size(ControlSize::Regular)
                            .disabled(!active.is_connected())
                            .on_press(|app: &mut AppState| {
                                app.create_new_session();
                                app.active_modal = None;
                            })
                            .build(k),
                        ),
                ),
        )
        .build(k, layer);
}

type PaletteAction = (&'static str, &'static str, Box<dyn Fn(&mut AppState)>);

fn render_command_palette(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let q = s.palette_query.text.trim().to_ascii_lowercase();
    let is_connected = s.active_connection().is_connected();

    let mut actions: Vec<PaletteAction> = vec![
        (
            "New Agent Connection",
            "Open a parallel ACP connection",
            Box::new(|app| {
                app.add_connection();
                app.active_modal = None;
            }),
        ),
        (
            "Manage ACP Agents & Registry",
            "Edit local/remote profiles or browse the ACP Registry",
            Box::new(|app| app.open_agents_modal()),
        ),
        (
            "Session Context & MCP Servers",
            "Configure system prompt, workspace MCP, and MCP servers",
            Box::new(|app| app.open_setup_modal()),
        ),
        (
            "Application Settings",
            "Theme, notifications, session grouping, and voice input",
            Box::new(|app| app.open_settings_modal()),
        ),
        (
            "Toggle Sidebar",
            "Show or hide the sessions sidebar",
            Box::new(|app| {
                app.toggle_sidebar();
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Current Folder Sessions Only",
            "Filter sidebar sessions to the active workspace directory",
            Box::new(|app| {
                app.toggle_filter_cwd();
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Activity Timeline",
            "View branching git-graph timeline of agent & subagent activity",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::Activity);
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Debug Log Inspector",
            "Inspect live ACP JSON-RPC traffic",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::DebugLog);
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Project Files",
            "Browse workspace files and attach to prompts",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::Files);
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Git Changes",
            "Inspect modified files and unified diffs",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::GitChanges);
                app.active_modal = None;
            }),
        ),
        (
            "Export Transcript (Markdown)",
            "Write active session transcript as .md",
            Box::new(|app| {
                app.export_active_transcript(ExportFormat::Markdown);
                app.active_modal = None;
            }),
        ),
        (
            "Export Transcript (JSON)",
            "Write active session transcript as .json",
            Box::new(|app| {
                app.export_active_transcript(ExportFormat::Json);
                app.active_modal = None;
            }),
        ),
    ];

    if is_connected {
        actions.insert(
            0,
            (
                "New Session",
                "Start a fresh ACP session",
                Box::new(|app| {
                    app.create_new_session();
                    app.active_modal = None;
                }),
            ),
        );
        actions.insert(
            1,
            (
                "Fork Active Session",
                if s.can_fork_active_session() {
                    "Branch conversation history into a new session"
                } else {
                    "Send a message and wait for the turn to finish before forking"
                },
                Box::new(|app| {
                    app.fork_active_session();
                    app.active_modal = None;
                }),
            ),
        );
    }

    let mut list = col().key("palette-list").w_full().gap(2.0);
    let mut shown = 0usize;
    for (ix, (label, desc, handler)) in actions.into_iter().enumerate() {
        if !q.is_empty()
            && !label.to_ascii_lowercase().contains(&q)
            && !desc.to_ascii_lowercase().contains(&q)
        {
            continue;
        }
        shown += 1;
        let disabled = label == "Fork Active Session" && !s.can_fork_active_session();
        let shortcut = match label {
            "New Session" => Some(if cfg!(target_os = "macos") {
                "⌘N"
            } else if cfg!(target_os = "linux") {
                "Super+N"
            } else {
                "Ctrl+N"
            }),
            "Toggle Sidebar" => Some(if cfg!(target_os = "macos") {
                "⌘B"
            } else if cfg!(target_os = "linux") {
                "Super+B"
            } else {
                "Ctrl+B"
            }),
            "Application Settings" => Some(if cfg!(target_os = "macos") {
                "⌘,"
            } else if cfg!(target_os = "linux") {
                "Super+,"
            } else {
                "Ctrl+,"
            }),
            _ => None,
        };
        let mut item = row()
            .key(format!("pal-item-{ix}"))
            .role("button")
            .label(label)
            .help(desc)
            .tab_index(0)
            .cursor(Cursor::Pointer)
            .w_full()
            .h(48.0)
            .px(10.0)
            .center_y()
            .gap(10.0)
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .on_press(move |app: &mut AppState| {
                if !disabled {
                    handler(app);
                }
            })
            .child(
                col()
                    .key(format!("pal-text-{ix}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text(label)
                            .font(k.ty.small_medium)
                            .color(k.c.text_base)
                            .truncate(),
                    )
                    .child(text(desc).font(k.ty.small).color(k.c.text_muted).truncate()),
            );
        if let Some(shortcut) = shortcut {
            item = item.child(
                el().key(format!("pal-shortcut-{ix}"))
                    .px(6.0)
                    .py(3.0)
                    .radius(k.radius.sm)
                    .fill(k.c.layer_02)
                    .child(text(shortcut).font(k.ty.small).color(k.c.text_muted)),
            );
        }
        list = list.child(item.opacity(if disabled { 0.5 } else { 1.0 }));
    }

    if shown == 0 {
        list = list.child(
            text("No matching commands")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }

    Dialog::new("dialog-command-palette", "Command Palette")
        .open(true)
        .width(620.0)
        .height(480.0)
        .body_scrollable(false)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .child(
            col()
                .key("palette-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(8.0)
                .child(
                    TextInput::new(&s.palette_query)
                        .width(None)
                        .placeholder("Type a command…")
                        .on_edit(|app: &mut AppState| &mut app.palette_query)
                        .build(k),
                )
                .child(list.grow(1.0).min_h(0.0).scroll(ScrollSpec {
                    stick_bottom: false,
                })),
        )
        .build(k, layer);
}

fn render_agents_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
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

fn render_setup_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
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
                .child(
                    col()
                        .gap(4.0)
                        .child(
                            text("Session System Prompt")
                                .font(k.ty.small_medium)
                                .color(k.c.text_base),
                        )
                        .child(
                            TextArea::new(&s.setup_modal.system_prompt)
                                .width(None)
                                .placeholder("Optional instructions appended to new sessions…")
                                .auto_grow(2, 4)
                                .on_edit(|app: &mut AppState| &mut app.setup_modal.system_prompt)
                                .build(k),
                        ),
                );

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
        SetupTab::Registry => super::mcp_registry::render_registry_tab(s, k),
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

fn render_settings_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let settings = s.settings_store.settings();

    let theme_row = row()
        .key("settings-theme-row")
        .gap(6.0)
        .child(
            Button::new("System")
                .variant(if settings.theme == ThemePreference::System {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().theme = ThemePreference::System;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Dark")
                .variant(if settings.theme == ThemePreference::Dark {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().theme = ThemePreference::Dark;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Light")
                .variant(if settings.theme == ThemePreference::Light {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().theme = ThemePreference::Light;
                    app.persist_settings();
                })
                .build(k),
        );

    let scale_row = row()
        .key("settings-scale-row")
        .gap(6.0)
        .child(
            Button::new("Compact")
                .variant(if settings.font_scale == FontScale::Compact {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().font_scale = FontScale::Compact;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Default")
                .variant(if settings.font_scale == FontScale::Default {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().font_scale = FontScale::Default;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Large")
                .variant(if settings.font_scale == FontScale::Large {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().font_scale = FontScale::Large;
                    app.persist_settings();
                })
                .build(k),
        );

    let speech_presets = row()
        .key("speech-presets")
        .gap(6.0)
        .child(
            Button::new("OpenAI Whisper")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().speech.backend =
                        SpeechBackend::OpenAiCompatible;
                    app.settings_form.speech_endpoint = rune::TextEdit::new(DEFAULT_STT_ENDPOINT);
                    app.settings_form.speech_model = rune::TextEdit::new(DEFAULT_STT_MODEL);
                })
                .build(k),
        )
        .child(
            Button::new("Groq Whisper")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().speech.backend =
                        SpeechBackend::OpenAiCompatible;
                    app.settings_form.speech_endpoint = rune::TextEdit::new(GROQ_STT_ENDPOINT);
                    app.settings_form.speech_model = rune::TextEdit::new(GROQ_STT_MODEL);
                })
                .build(k),
        )
        .child(
            Button::new("Local Whisper")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().speech.backend =
                        SpeechBackend::OpenAiCompatible;
                    app.settings_form.speech_endpoint = rune::TextEdit::new(LOCAL_WHISPER_ENDPOINT);
                    app.settings_form.speech_model = rune::TextEdit::new("whisper-1");
                })
                .build(k),
        );

    let content = col()
        .key("settings-body")
        .w_full()
        .gap(12.0)
        .child(
            col()
                .gap(4.0)
                .child(
                    text("Appearance")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(theme_row),
        )
        .child(
            col()
                .gap(4.0)
                .child(
                    text("Font scale")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(scale_row),
        )
        .child(
            Switch::new(settings.auto_connect_default_agent)
                .label("Auto-connect default agent on startup")
                .on_toggle(|app: &mut AppState| {
                    let st = app.settings_store.settings_mut();
                    st.auto_connect_default_agent = !st.auto_connect_default_agent;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Switch::new(settings.desktop_notifications)
                .label("Desktop notifications for background turns")
                .on_toggle(|app: &mut AppState| {
                    let st = app.settings_store.settings_mut();
                    st.desktop_notifications = !st.desktop_notifications;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Switch::new(settings.session_grouping == SessionGrouping::ByDirectory)
                .label("Group sidebar sessions by workspace folder")
                .on_toggle(|app: &mut AppState| app.toggle_session_grouping())
                .build(k),
        )
        .child(
            Switch::new(settings.filter_sessions_by_cwd)
                .label("Only show sessions for current folder")
                .on_toggle(|app: &mut AppState| app.toggle_filter_cwd())
                .build(k),
        )
        .child(
            col()
                .gap(4.0)
                .child(
                    text("Default system prompt")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(
                    TextArea::new(&s.settings_form.default_system_prompt)
                        .width(None)
                        .placeholder("Optional default instructions…")
                        .auto_grow(2, 4)
                        .on_edit(|app: &mut AppState| &mut app.settings_form.default_system_prompt)
                        .build(k),
                ),
        )
        .child(
            col()
                .gap(6.0)
                .child(
                    text("Speech-to-Text (agentpool-core::speech)")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(speech_presets)
                .child(
                    TextField::new("Endpoint URL", &s.settings_form.speech_endpoint)
                        .on_edit(|app: &mut AppState| &mut app.settings_form.speech_endpoint)
                        .build(k),
                )
                .child(
                    TextField::new("Model", &s.settings_form.speech_model)
                        .on_edit(|app: &mut AppState| &mut app.settings_form.speech_model)
                        .build(k),
                ),
        );

    let footer = row()
        .key("settings-footer")
        .w_full()
        .gap(8.0)
        .child(
            text(s.settings_store.path().display().to_string())
                .font(k.ty.mono)
                .color(k.c.text_faint),
        )
        .child(spacer())
        .child(
            Button::new("Save")
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| app.save_settings_form())
                .build(k),
        );

    Dialog::new("dialog-settings", "Application Settings")
        .open(true)
        .width(600.0)
        .height(560.0)
        .body_scrollable(true)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .footer(footer)
        .child(content)
        .build(k, layer);
}

fn render_providers_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let mut body = col().key("providers-body").w_full().gap(8.0);
    let providers = &s.active_connection().providers;
    let editing_id = s.providers_modal.editing_id.as_deref();

    body = body.child(
        row()
            .key("providers-toolbar")
            .w_full()
            .center_y()
            .child(
                text(format!("{} advertised provider(s)", providers.len()))
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            )
            .child(spacer())
            .child(
                Button::new("Refresh")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::REFRESH)
                    .on_press(|app: &mut AppState| app.refresh_providers())
                    .build(k),
            ),
    );

    if providers.is_empty() {
        body = body.child(
            text("No LLM providers advertised by the active agent.")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }

    for (ix, prov) in providers.iter().enumerate() {
        let pid = prov.provider_id.clone();
        let pid_edit = pid.clone();
        let pid_disable = pid.clone();
        let is_editing = editing_id == Some(pid.as_str());

        let mut hdr = row()
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(6.0)
            .child(
                text(prov.provider_id.clone())
                    .font(k.ty.small_medium)
                    .color(k.c.text_base)
                    .truncate()
                    .min_w(0.0),
            )
            .child(
                Badge::new(if prov.required {
                    "Required"
                } else {
                    "Optional"
                })
                .variant(if prov.required {
                    BadgeVariant::Warning
                } else {
                    BadgeVariant::Subtle
                })
                .build(k),
            );
        if let Some(cur) = &prov.current {
            hdr = hdr.child(
                Badge::new(cur.api_type.label().to_string())
                    .variant(BadgeVariant::Accent)
                    .build(k),
            );
        }
        hdr = hdr.child(spacer()).child(
            Button::new(if is_editing { "Cancel" } else { "Configure" })
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| {
                    if app.providers_modal.editing_id.as_deref() == Some(pid_edit.as_str()) {
                        app.providers_modal.editing_id = None;
                        app.providers_modal.error = None;
                    } else {
                        app.open_provider_editor(&pid_edit);
                    }
                })
                .build(k),
        );
        if !prov.required && prov.current.is_some() {
            hdr = hdr.child(
                Button::new("Disable")
                    .variant(ButtonVariant::Danger)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| app.disable_provider(pid_disable.clone()))
                    .build(k),
            );
        }

        let mut card = col()
            .key(format!("prov-{ix}"))
            .w_full()
            .padding(10.0)
            .gap(6.0)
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
            .child(hdr)
            .child(
                text(
                    prov.current
                        .as_ref()
                        .map(|c| c.base_url.clone())
                        .unwrap_or_else(|| "Not configured".into()),
                )
                .font(k.ty.mono)
                .color(k.c.text_muted)
                .truncate(),
            );

        if is_editing {
            let mut proto_row = row().key(format!("prov-protos-{ix}")).gap(6.0).flex_wrap();
            for (pix, proto) in prov.supported.iter().enumerate() {
                let is_sel = &s.providers_modal.protocol == proto;
                let proto_clone = proto.clone();
                proto_row = proto_row.child(
                    el().key(format!("prov-proto-{ix}-{pix}")).child(
                        Button::new(proto.label().to_string())
                            .variant(if is_sel {
                                ButtonVariant::Contrast
                            } else {
                                ButtonVariant::Outline
                            })
                            .control_size(ControlSize::Regular)
                            .on_press(move |app: &mut AppState| {
                                app.providers_modal.protocol = proto_clone.clone();
                            })
                            .build(k),
                    ),
                );
            }
            let mut form = col()
                .key(format!("prov-form-{ix}"))
                .w_full()
                .gap(8.0)
                .pt(4.0)
                .child(proto_row)
                .child(
                    TextField::new("Base URL", &s.providers_modal.base_url)
                        .placeholder("https://api.openai.com/v1")
                        .on_edit(|app: &mut AppState| &mut app.providers_modal.base_url)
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
                            TextArea::new(&s.providers_modal.headers)
                                .width(None)
                                .placeholder("Authorization: Bearer sk-…")
                                .auto_grow(2, 4)
                                .on_edit(|app: &mut AppState| &mut app.providers_modal.headers)
                                .build(k),
                        ),
                );
            if let Some(err) = &s.providers_modal.error {
                form = form.child(text(err.clone()).font(k.ty.small).color(k.c.danger.fg));
            }
            form = form.child(
                row().w_full().child(spacer()).child(
                    Button::new("Save provider")
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Regular)
                        .on_press(|app: &mut AppState| app.save_provider_form())
                        .build(k),
                ),
            );
            card = card.child(form);
        }

        body = body.child(card);
    }

    Dialog::new("dialog-providers", "LLM Providers")
        .open(true)
        .width(620.0)
        .height(520.0)
        .body_scrollable(true)
        .click_outside(true)
        .on_close(|app: &mut AppState| {
            app.providers_modal.editing_id = None;
            app.active_modal = None;
        })
        .child(body)
        .build(k, layer);
}

fn render_skills_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let conn = s.active_connection();
    let skills = merge_skills_for_inspector(
        conn.active_session().thread.available_commands(),
        &conn.local_skills,
    );
    let q = s.skills_search.text.trim().to_ascii_lowercase();

    let mut list = col().key("skills-list").w_full().gap(6.0);
    for (ix, sk) in skills.iter().enumerate() {
        let desc = sk.description.as_deref().unwrap_or("");
        if !q.is_empty()
            && !sk.name.to_ascii_lowercase().contains(&q)
            && !desc.to_ascii_lowercase().contains(&q)
        {
            continue;
        }
        let src_label = match sk.source {
            InspectableSkillSource::Agent => "Agent",
            InspectableSkillSource::LocalProject => "Project",
            InspectableSkillSource::LocalUser => "User",
        };
        let sk_name = sk.name.clone();
        let sk_path = sk.path.clone();
        let mut r = row()
            .key(format!("skill-row-{ix}"))
            .w_full()
            .min_w(0.0)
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
                        row()
                            .w_full()
                            .min_w(0.0)
                            .center_y()
                            .gap(6.0)
                            .child(
                                text(sk.name.clone())
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_base)
                                    .truncate()
                                    .min_w(0.0),
                            )
                            .child(Badge::new(src_label).variant(BadgeVariant::Subtle).build(k)),
                    )
                    .child(
                        text(desc.to_string())
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
            )
            .child(
                Button::new("Attach")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        let list = &mut app.active_session_mut().selected_skills;
                        if !list.contains(&sk_name) {
                            list.push(sk_name.clone());
                        }
                        app.active_modal = None;
                    })
                    .build(k),
            );
        if let Some(path) = sk_path {
            r = r.child(
                Button::new("View")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Regular)
                    .on_press(move |app: &mut AppState| {
                        app.open_file_in_viewer(path.clone());
                        app.active_modal = None;
                    })
                    .build(k),
            );
        }
        list = list.child(r);
    }

    Dialog::new("dialog-skills", "Agent Skills")
        .open(true)
        .width(600.0)
        .height(480.0)
        .body_scrollable(false)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .child(
            col()
                .key("skills-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(8.0)
                .child(
                    TextInput::new(&s.skills_search)
                        .width(None)
                        .placeholder("Filter skills…")
                        .on_edit(|app: &mut AppState| &mut app.skills_search)
                        .build(k),
                )
                .child(list.grow(1.0).min_h(0.0).scroll(ScrollSpec {
                    stick_bottom: false,
                })),
        )
        .build(k, layer);
}

/// The env var lines of the agent profile form (`KEY=VALUE`, one per line); values in the
/// keyring show masked.
fn env_lines_field(s: &AppState, k: &Kit) -> El {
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
