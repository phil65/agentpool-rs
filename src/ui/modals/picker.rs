use agentpool_core::services::agent::{ConfigCategoryUi, ConfigOptionKindUi};
use rune::{Cursor, El, ScrollSpec, SurfaceFit, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, TextInput};
use rune_theme_opencode::icons;

use crate::state::{ActiveModal, AppState};

pub(super) fn render_agent_picker(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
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
