//! AgentPool ACP v2 desktop client — experimental Rune frontend over `agentpool-core`.
//!
//! Run interactively:
//! ```sh
//! cargo run
//! ```
//! Render any demo scene headlessly to PNG (no display server required):
//! ```sh
//! cargo run -- --snap target/rune-snapshots/full.png --scene full
//! cargo run -- --list-scenes
//! ```

#![forbid(unsafe_code)]

mod demo;
mod secrets;
mod speech;
mod state;
mod ui;
mod worker;

use rune::AppSpec;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt as _, util::SubscriberInitExt as _};

use crate::state::AppState;

// Linux: use mimalloc for Rust allocations to avoid glibc `malloc_trim` stalls on UI frames,
// while Rune trims C-library arenas (Mesa/Vulkan/fontconfig) off the UI thread at rest.
#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn init_logging() {
    let debug = std::env::args().any(|arg| arg == "--debug" || arg == "-d");
    let filter = if debug {
        EnvFilter::new("debug")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"))
    };
    let _ = tracing_subscriber::registry()
        .with(fmt::layer().with_target(true))
        .with(filter)
        .try_init();
}

/// The theme's fonts plus Virgil, the hand-drawn font of Excalidraw drawings (`ui::sketch`).
fn app_fonts() -> &'static [&'static [u8]] {
    let mut fonts = rune_theme_opencode::FONTS.to_vec();
    fonts.push(excalidraw_core::fonts::VIRGIL_TTF);
    fonts.leak()
}

fn main() {
    init_logging();
    rune::text::set_pretty_wrap(true);
    rune::text::prewarm_system_fonts();
    // The windows' id on Linux (Wayland `app_id`, X11 `WM_CLASS`): by it a desktop finds
    // `agentpool-rs.desktop` of the deb / rpm, and so the icon (`packaging/linux/`).
    rune::set_app_id("agentpool-rs");
    rune::App::new(AppSpec::<AppState> {
        scenes: demo::SCENES,
        fonts: app_fonts(),
        families: rune_theme_opencode::FAMILIES,
        setup: Some(AppState::setup),
        poll: Some(AppState::poll),
        on_key: Some(AppState::on_key),
        ..AppSpec::new("AgentPool", (1320.0, 860.0), AppState::init, ui::view)
    })
    .on_focus(AppState::on_window_focus)
    .on_quit(AppState::on_quit)
    .trim_c_heap_at_rest(true)
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentpool_core::services::agent::{AgentEvent, ConnectionStatus, SessionActivity};
    use rune::{Env, Runtime};

    fn make_runtime(scene: fn(&mut AppState)) -> Runtime<AppState> {
        let mut s = AppState::init();
        scene(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        rt.frame(0.0);
        rt
    }

    #[test]
    fn settings_body_scrolls_while_footer_stays_fixed() {
        let mut rt = make_runtime(demo::scene_settings);
        let ([x, y, w, _], _) = rt.presented("settings-theme-row").expect("settings row");
        let ([_, footer_y, _, _], _) = rt.presented("settings-footer").expect("footer");
        rt.wheel(x + w / 2.0, 400.0, -320.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let ([_, row_after, _, _], _) = rt.presented("settings-theme-row").expect("settings row");
        let ([_, footer_after, _, _], _) = rt.presented("settings-footer").expect("footer");
        assert!(row_after < y - 10.0, "settings content did not scroll");
        assert!(
            (footer_after - footer_y).abs() < 1.0,
            "footer moved with content"
        );
    }

    #[test]
    fn setup_form_scrolls_while_tabs_stay_fixed() {
        let mut rt = make_runtime(demo::scene_setup);
        rt.update(|s, _| {
            let preset = s.settings_store.settings().mcp_server_presets[0].clone();
            s.settings_store
                .settings_mut()
                .mcp_server_presets
                .extend(std::iter::repeat_n(preset, 8));
        });
        rt.frame(1.0 / 60.0);
        let ([x, y, w, _], _) = rt.presented("mcp-add-box").expect("add server form");
        let ([_, tabs_y, _, _], _) = rt.presented("setup-tabs").expect("tabs");
        rt.wheel(x + w / 2.0, 400.0, -320.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let ([_, form_after, _, _], _) = rt.presented("mcp-add-box").expect("add server form");
        let ([_, tabs_after, _, _], _) = rt.presented("setup-tabs").expect("tabs");
        assert!(
            (form_after - y).abs() > 10.0,
            "setup content did not scroll"
        );
        assert!((tabs_after - tabs_y).abs() < 1.0, "tabs moved with content");
    }

    #[test]
    fn saved_agents_share_one_connection_each_without_opening_sessions() {
        use std::collections::BTreeMap;

        use agentpool_core::services::agent::{AgentProfile, AgentProfileStore};

        let mut state = AppState::init();
        state.agent_profiles =
            AgentProfileStore::empty(std::env::temp_dir().join("agentpool-quota-profiles.json"));
        state.agent_profiles.upsert(AgentProfile::custom(
            "claude",
            "Claude",
            "claude-agent-acp",
            vec![],
            BTreeMap::new(),
        ));
        state.agent_profiles.upsert(AgentProfile::custom(
            "codex",
            "Codex",
            "codex-acp",
            vec![],
            BTreeMap::new(),
        ));
        state.selected_profile_id = Some("codex".into());

        state.ensure_saved_agent_connections();
        assert_eq!(state.connections.len(), 2);

        assert_eq!(
            state.active_connection().active_profile_id.as_deref(),
            Some("codex")
        );
        assert!(
            state
                .connections
                .iter()
                .all(|conn| conn.open_sessions.is_empty())
        );
        assert!(state.connections.iter().all(|conn| conn.is_connecting()));

        state.ensure_saved_agent_connections();
        assert_eq!(state.connections.len(), 2);

        let claude_id = state
            .connections
            .iter()
            .find(|conn| conn.active_profile_id.as_deref() == Some("claude"))
            .unwrap()
            .id;
        state.connection_mut(claude_id).unwrap().status = ConnectionStatus::Connected {
            agent_name: "Claude".into(),
            agent_version: None,
            auth_methods: vec![],
        };
        state.connect_profile_by_id("claude");
        assert_eq!(state.active_connection_id, claude_id);
        assert_eq!(state.connections.len(), 2);
    }

    #[test]
    fn an_agent_turned_off_is_gone_until_it_is_turned_on() {
        use std::collections::BTreeMap;

        use agentpool_core::services::agent::{AgentProfile, AgentProfileStore};

        let folder = std::env::temp_dir().join(format!("agentpool-off-{}", std::process::id()));
        let file = folder.join("agents.json");
        let mut state = AppState::init();
        state.agent_profiles = AgentProfileStore::empty(file.clone());
        for id in ["claude", "codex"] {
            let profile = AgentProfile::custom(id, id, id, vec![], BTreeMap::new());
            state.agent_profiles.upsert(profile);
        }
        state.selected_profile_id = Some("claude".into());
        state.ensure_saved_agent_connections();
        assert_eq!(state.connections.len(), 2);

        state.toggle_agent_profile("claude");
        assert!(AgentProfileStore::load_from(file.clone()).profiles()[0].disabled);
        assert_eq!(state.selected_profile_id.as_deref(), Some("codex"));
        state.ensure_saved_agent_connections();
        state.start_agent_profile("claude");
        state.connect_profile_by_id("claude");
        let agents = |state: &AppState| -> Vec<Option<String>> {
            let connections = state.connections.iter();
            connections.map(|c| c.active_profile_id.clone()).collect()
        };
        assert_eq!(agents(&state), [Some("codex".to_owned())]);

        // The last connection can't be closed.
        state.toggle_agent_profile("codex");
        assert_eq!(state.connections.len(), 1);
        assert_eq!(state.selected_profile_id, None);
        state.connections[0].status = ConnectionStatus::Disconnected;
        state.connect_profile_by_id("codex");
        let log = state.connections[0].debug_log.entries();
        assert!(!log.iter().any(|entry| entry.kind == "reconnect"));

        state.toggle_agent_profile("claude");
        state.start_agent_profile("claude");
        assert!(agents(&state).contains(&Some("claude".to_owned())));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn changes_others_make_to_the_agents_are_taken_over() {
        use std::collections::BTreeMap;

        use agentpool_core::services::agent::{AgentProfile, AgentProfileStore};

        let folder = std::env::temp_dir().join(format!("agentpool-others-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let file = folder.join("agents.json");
        let profile = |id: &str| AgentProfile::custom(id, id, id, vec![], BTreeMap::new());
        let mut state = AppState::init();
        state.agent_profiles = AgentProfileStore::empty(file.clone());
        for id in ["claude", "codex", "gemini"] {
            state.agent_profiles.upsert(profile(id));
        }
        state.agent_profiles.save().unwrap();
        state.selected_profile_id = Some("claude".into());
        state.ensure_saved_agent_connections();
        assert_eq!(state.connections.len(), 3);

        let mut other = AgentProfileStore::load_from(file.clone());
        other.set_disabled("claude", true);
        other.upsert(profile("new"));
        other.save().unwrap();
        // The app has not looked at the file since, and saves a change of its own.
        state.toggle_agent_profile("codex");
        let off = |store: &AgentProfileStore| -> Vec<(String, bool)> {
            let profiles = store.profiles().iter();
            profiles.map(|p| (p.id.clone(), p.disabled)).collect()
        };
        let expected = [
            ("claude", true),
            ("codex", true),
            ("gemini", false),
            ("new", false),
        ];
        let expected = expected.map(|(id, off)| (id.to_owned(), off));
        assert_eq!(off(&AgentProfileStore::load_from(file.clone())), expected);
        assert_eq!(off(&state.agent_profiles), expected);
        let connections = state.connections.iter();
        let agents: Vec<_> = connections
            .map(|c| c.active_profile_id.as_deref())
            .collect();
        assert_eq!(agents, [Some("gemini")]);
        assert_eq!(state.selected_profile_id.as_deref(), Some("gemini"));

        // The user sees it on and turns it off, which another one has done already.
        other.refresh().unwrap();
        other.set_disabled("gemini", true);
        other.save().unwrap();
        state.toggle_agent_profile("gemini");
        assert!(state.agent_profiles.find("gemini").unwrap().disabled);

        // The form does not show who allows, and leaves it as it is.
        let allow = agentpool_core::services::agent::Permissions::Allow;
        let mut allowed = profile("new");
        allowed.permissions = allow;
        other.upsert(allowed);
        other.save().unwrap();
        state.open_agent_profile_editor("new");
        state.save_agent_profile_form();
        let saved = AgentProfileStore::load_from(file.clone());
        assert_eq!(saved.find("new").unwrap().permissions, allow);

        other.refresh().unwrap();
        other.remove("new");
        other.save().unwrap();
        state.open_agent_profile_editor("new");
        state.save_agent_profile_form();
        assert!(state.agent_profiles.find("new").is_none());
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn stopping_and_starting_an_agent_does_not_change_selection() {
        let mut state = AppState::init();
        demo::scene_full(&mut state);
        state.switch_connection(2);

        state.stop_agent_profile("claude-acp");
        assert_eq!(state.active_connection_id, 2);
        assert!(
            state.connections[0]
                .debug_log
                .entries()
                .iter()
                .any(|entry| entry.kind == "disconnect")
        );

        state.connections[0].status = ConnectionStatus::Disconnected;
        state.start_agent_profile("claude-acp");
        assert_eq!(state.active_connection_id, 2);
        assert!(state.connections[0].is_connecting());

        state.connections[1].status = ConnectionStatus::Disconnected;
        state.connections[1].last_connect_target = Some(
            agentpool_core::services::agent::AgentLaunchTarget::CommandLine("opencode acp".into()),
        );
        state.switch_connection(1);
        state.start_connection(2);
        assert_eq!(state.active_connection_id, 1);
        assert!(state.connections[1].is_connecting());
    }

    #[test]
    fn fork_is_unavailable_until_the_active_session_has_conversation_history() {
        let mut state = AppState::init();
        let conn = state.active_connection_mut();
        conn.status = ConnectionStatus::Connected {
            agent_name: "Codex".into(),
            agent_version: None,
            auth_methods: vec![],
        };
        conn.capabilities.can_fork_session = true;
        conn.active_session_id = Some("fresh".into());
        conn.open_sessions.insert(
            "fresh".into(),
            state::OpenSessionState::new(Some("fresh".into()), None),
        );

        assert!(!state.can_fork_active_session());
        state.fork_active_session();
        assert!(state.active_connection().debug_log.entries().is_empty());

        state
            .active_session_mut()
            .thread
            .push_user_message("hello", vec![]);
        assert!(!state.can_fork_active_session());
        state
            .active_session_mut()
            .thread
            .apply_event(&AgentEvent::SessionState(SessionActivity::Idle {
                stop_reason: None,
            }));
        assert!(state.can_fork_active_session());
        state.fork_active_session();
        assert_eq!(state.active_connection().debug_log.entries().len(), 1);
        assert_eq!(
            state.active_connection().debug_log.entries()[0].kind,
            "session/fork"
        );
    }

    #[test]
    fn renders_all_demo_scenes_headlessly_without_panicking() {
        for &(name, scene_fn) in demo::SCENES {
            for (w, h) in [(1320.0_f32, 860.0_f32), (820.0_f32, 620.0_f32)] {
                let mut s = AppState::init();
                scene_fn(&mut s);
                let env = Env {
                    system_dark: !name.ends_with("-light"),
                    scale: 1.0,
                };
                let mut rt = Runtime::new(s, ui::view, (w, h), env);
                rt.frame(0.0);
                rt.frame(1.0 / 60.0);
                assert!(
                    rt.presented("app-shell").is_some(),
                    "scene `{name}` ({w}x{h}) should mount app-shell"
                );
                let ([_, _, tw, th], _) = rt
                    .presented("toolbar-title")
                    .unwrap_or_else(|| panic!("scene `{name}` ({w}x{h}) missing toolbar-title"));
                assert!(
                    tw.is_finite() && th.is_finite() && tw > 0.0 && th > 0.0,
                    "scene `{name}` ({w}x{h}) invalid toolbar bounds: {tw}x{th}"
                );
            }
        }
    }

    #[test]
    fn full_scene_toggles_inspector_and_command_palette() {
        let mut rt = make_runtime(demo::scene_full);
        assert!(!rt.state.inspector_pane.is_open());
        assert_eq!(rt.state.active_modal, None);

        rt.update(|s, _| s.toggle_inspector_tab(state::InspectorTab::DebugLog));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.inspector_pane.is_open());
        assert!(rt.presented("inspector-panel").is_some());

        rt.update(|s, _| s.active_modal = Some(state::ActiveModal::CommandPalette));
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("palette-list").is_some());
    }

    #[test]
    fn command_palette_keeps_shortcuts_inside_rows_and_dispatches_clicks() {
        let mut rt = make_runtime(demo::scene_palette);
        let (req_tx, req_rx) = async_channel::unbounded();
        rt.update(|s, _| s.active_connection_mut().request_tx = req_tx);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }

        let ([rx, _, rw, _], _) = rt.presented("pal-item-0").expect("first command");
        let ([sx, _, sw, _], _) = rt.presented("pal-shortcut-0").expect("shortcut");
        assert!(sx > rx + rw / 2.0);
        assert!(sx + sw <= rx + rw + 0.5);

        let ([x, y, w, h], _) = rt.presented("pal-item-0").expect("first command");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        rt.frame(1.0 / 60.0);
        assert!(matches!(
            req_rx.try_recv(),
            Ok(agentpool_core::services::agent::AgentRequest::NewSession { .. })
        ));
    }

    #[test]
    fn inspector_renders_file_tree_code_view_and_find_bar_highlights() {
        let mut rt = make_runtime(demo::scene_full);

        // 1. Files tab mounts `FileTree` and supports live filtering
        rt.update(|s, _| {
            s.toggle_inspector_tab(state::InspectorTab::Files);
            s.active_connection_mut().files_search = rune::TextEdit::new("transcript");
            s.active_connection_mut().apply_files_filter();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("files-tab").is_some());
        assert_eq!(
            rt.state
                .active_connection()
                .workspace_file_tree
                .visible_len(),
            3,
            "filtered tree shows `src` -> `ui` -> `transcript.rs`"
        );

        // 2. File Viewer tab mounts syntax-highlighted `CodeView`
        rt.update(|s, _| {
            s.file_viewer = Some(state::FileViewerState {
                path: std::path::PathBuf::from("src/main.rs"),
                language: "rust",
                content: Some("fn main() {\n    println!(\"hello\");\n}\n".into()),
                truncated: false,
                loading: false,
                error: None,
            });
            s.inspector_tab = state::InspectorTab::FileViewer;
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("viewer-code:src/main.rs").is_some());

        // 3. Transcript `FindBar` opens, without matches at first, and highlights them inside
        // `Markdown`
        rt.update(|s, _| s.active_session_mut().search_open = true);
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("transcript-search-bar").is_some());
        rt.update(|s, _| {
            let sess = s.active_session_mut();
            sess.search_input = rune::TextEdit::new("agentpool");
            sess.recompute_search();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("transcript-search-bar").is_some());
    }

    #[test]
    fn subagent_scene_displays_breadcrumbs_and_returns_to_parent() {
        let mut rt = make_runtime(demo::scene_subagent);
        assert!(rt.presented("subagent-header").is_some());
        assert!(rt.presented("subagent-footer").is_some());

        rt.update(|s, _| s.inspect_subagent(None));
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("composer-box").is_some());
    }

    #[test]
    fn overlays_scene_renders_permission_elicitation_and_queue() {
        let rt = make_runtime(demo::scene_overlays);
        assert!(rt.presented("overlay-permission").is_some());
        assert!(rt.presented("overlay-elicitation").is_some());
        assert!(rt.presented("overlay-queue").is_some());
    }

    #[test]
    fn the_shared_server_tab_shows_what_runs_or_how_to_start_one() {
        let rt = make_runtime(demo::scene_shared_server);
        for key in [
            "shared-prompt-0",
            "shared-prompt-2",
            "shared-script-5b1f09c2",
            "shared-script-2fe8aa01",
            "shared-agent-gemini",
        ] {
            assert!(rt.presented(key).is_some(), "{key}");
        }
        let mut rt = make_runtime(demo::scene_shared_server_none);
        assert!(rt.presented("modal-note").is_some());
        assert!(rt.presented("modal-error").is_none());
        rt.update(|s, _| {
            s.shared_server_acted(Err("no".into()), state::SharedServerView::Loading);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("modal-error").is_some());
    }

    #[test]
    fn agents_dialog_clips_long_profile_text_and_scrolls_below_fixed_tabs() {
        let mut state = AppState::init();
        demo::scene_agents(&mut state);
        let mut rt = Runtime::new(
            state,
            ui::view,
            (720.0, 600.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        rt.update(|s, _| {
            let mut profile = s.agent_profiles.find("claude-acp").unwrap().clone();
            profile.name = "An extremely long configured agent name ".repeat(12);
            profile.source = agentpool_core::services::agent::AgentSource::Custom {
                command: std::path::PathBuf::from("very-long-command-name".repeat(30)),
                args: Vec::new(),
                env: std::collections::BTreeMap::new(),
            };
            s.agent_profiles.upsert(profile);
        });
        rt.frame(1.0 / 60.0);

        let ([card_x, card_y, card_w, card_h], _) =
            rt.presented("prof-card-0").expect("first profile card");
        for key in ["prof-name-0", "prof-command-0"] {
            let ([x, _, w, _], _) = rt.presented(key).expect("bounded profile text");
            assert!(
                x >= card_x && x + w <= card_x + card_w + 0.5,
                "{key} escaped card"
            );
        }

        let ([_, tabs_y, _, _], _) = rt.presented("agents-tabs").expect("fixed tabs");
        rt.wheel(card_x + card_w / 2.0, card_y + card_h / 2.0, -320.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let ([_, tabs_after, _, _], _) = rt.presented("agents-tabs").expect("fixed tabs");
        let ([_, card_after, _, _], _) = rt.presented("prof-card-0").expect("scrolled card");
        assert!((tabs_after - tabs_y).abs() < 1.0);
        assert!(card_after < card_y - 10.0);
    }

    #[test]
    fn providers_modal_opens_editor_and_dispatches_set_and_disable() {
        let mut rt = make_runtime(demo::scene_full);
        assert!(rt.presented("tb-providers").is_none());
        rt.update(|s, _| s.active_modal = Some(state::ActiveModal::AgentPicker));
        rt.frame(1.0 / 60.0);
        let ([x, y, w, h], _) = rt.presented("picker-providers").expect("provider button");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        assert_eq!(rt.state.active_modal, Some(state::ActiveModal::Providers));
        assert!(rt.presented("providers-body").is_some());

        let (req_tx, req_rx) = async_channel::unbounded();
        rt.update(|s, _| {
            s.active_connection_mut().request_tx = req_tx;
            s.active_modal = Some(state::ActiveModal::Providers);
            s.open_provider_editor("anthropic");
            s.providers_modal.base_url = rune::TextEdit::new("https://proxy.internal/v1");
            s.providers_modal.headers = rune::TextEdit::new("X-Team: core");
            s.save_provider_form();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("providers-body").is_some());

        let req = req_rx.try_recv().expect("expected SetProvider request");
        assert!(matches!(
            req,
            agentpool_core::services::agent::AgentRequest::SetProvider {
                ref provider_id,
                ref base_url,
                ..
            } if provider_id == "anthropic" && base_url == "https://proxy.internal/v1"
        ));

        rt.update(|s, _| s.disable_provider("openai".into()));
        let req2 = req_rx.try_recv().expect("expected DisableProvider request");
        assert!(matches!(
            req2,
            agentpool_core::services::agent::AgentRequest::DisableProvider { ref provider_id }
                if provider_id == "openai"
        ));
    }

    #[test]
    fn composer_keyboard_navigates_slash_popup_and_prompt_history() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| {
            let sess = s.active_session_mut();
            sess.prompt_history.push("first prompt");
            sess.prompt_history.push("second prompt");
            sess.composer = rune::TextEdit::new("/");
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("slash-popup").is_some());

        // Down moves highlight, Tab accepts command
        rt.update(|s, _| {
            let down = rune::KeyEvent {
                key: rune::Key::Down,
                mods: rune::Mods::default(),
            };
            assert!(s.handle_composer_key(&down));
            assert_eq!(s.active_session().completion_index, 1);

            let tab = rune::KeyEvent {
                key: rune::Key::Tab,
                mods: rune::Mods::default(),
            };
            assert!(s.handle_composer_key(&tab));
            assert!(s.active_session().composer.text.starts_with('/'));
        });

        // Empty composer + Up/Down cycles PromptHistory
        rt.update(|s, _| {
            s.active_session_mut().composer = rune::TextEdit::new("");
            let up = rune::KeyEvent {
                key: rune::Key::Up,
                mods: rune::Mods::default(),
            };
            assert!(s.handle_composer_key(&up));
            assert_eq!(s.active_session().composer.text, "second prompt");
            assert!(s.handle_composer_key(&up));
            assert_eq!(s.active_session().composer.text, "first prompt");
        });
    }

    #[test]
    fn delegation_respects_depth_one_guard_and_completes_on_idle() {
        let mut rt = make_runtime(demo::scene_full);
        let (reply_tx, reply_rx) = async_channel::unbounded();

        // Depth=1 guard rejects targeting a non-delegated user session_id
        rt.update(|s, _| {
            s.settings_store
                .settings_mut()
                .workspace_mcp_allow_delegation = true;
            s.handle_mcp_ask_agent(
                42,
                "1".into(),
                "hello".into(),
                None,
                Some("sess-arch".into()),
                false,
                reply_tx,
            );
        });
        let err = reply_rx
            .try_recv()
            .expect("depth guard should reply immediately")
            .expect_err("non-delegated session must be rejected");
        assert!(err.contains("was not opened by `ask_agent`"));

        // Fresh delegated session -> SessionCreated -> Assistant text -> Idle returns DelegationOutcome
        let (reply_tx2, reply_rx2) = async_channel::unbounded();
        rt.update(|s, _| {
            s.handle_mcp_ask_agent(
                43,
                "1".into(),
                "summarize crates".into(),
                None,
                None,
                false,
                reply_tx2,
            );
            s.handle_agent_events_for(
                1,
                vec![
                    agentpool_core::services::agent::AgentEvent::SessionCreated {
                        session_id: "sess-del-43".into(),
                        cwd: None,
                        config_options: Vec::new(),
                        available_commands: Vec::new(),
                        delegation_id: Some(43),
                    },
                ],
            );
            s.handle_agent_events_for(
                1,
                vec![
                    agentpool_core::services::agent::AgentEvent::SessionEvent {
                        session_id: "sess-del-43".into(),
                        event: Box::new(agentpool_core::services::agent::AgentEvent::SessionState(
                            agentpool_core::services::agent::SessionActivity::Running,
                        )),
                    },
                    agentpool_core::services::agent::AgentEvent::SessionEvent {
                        session_id: "sess-del-43".into(),
                        event: Box::new(
                            agentpool_core::services::agent::AgentEvent::AgentMessageChunk {
                                message_id: "m-del".into(),
                                text: "Delegated reply OK".into(),
                            },
                        ),
                    },
                    agentpool_core::services::agent::AgentEvent::SessionEvent {
                        session_id: "sess-del-43".into(),
                        event: Box::new(agentpool_core::services::agent::AgentEvent::SessionState(
                            agentpool_core::services::agent::SessionActivity::Idle {
                                stop_reason: None,
                            },
                        )),
                    },
                ],
            );
        });
        let outcome = reply_rx2
            .try_recv()
            .expect("delegation should resolve on idle")
            .expect("delegation should succeed");
        assert_eq!(outcome.session_id, "sess-del-43");
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.response_text, "Delegated reply OK");
    }

    #[test]
    fn a_delegating_agent_cannot_choose_the_folder_of_local_tools() {
        use agentpool_core::services::agent::{AgentProfile, AgentSource};

        let mut rt = make_runtime(demo::scene_full);
        let project = std::env::current_dir().unwrap();
        rt.update(|s, _| {
            s.settings_store
                .settings_mut()
                .workspace_mcp_allow_delegation = true;
            for (id, local_tools) in [("no-tools", false), ("tools-1", true), ("tools-2", true)] {
                s.agent_profiles.upsert(AgentProfile {
                    id: id.into(),
                    name: id.into(),
                    icon_path: None,
                    source: AgentSource::Remote {
                        url: "ws://127.0.0.1:1".into(),
                        bearer_token: None,
                        headers: Default::default(),
                    },
                    default_config_options: Default::default(),
                    meta: None,
                    local_tools,
                    local_tools_trust_agent: false,
                    disabled: false,
                    permissions: Default::default(),
                    secret_keys: Vec::new(),
                    bearer_token_in_keyring: false,
                });
            }
            s.active_connection_mut().cwd = project.clone();
        });
        // The folder of the connection a delegation opens, or why it was refused.
        let mut ask = |target: &str, cwd: Option<std::path::PathBuf>| {
            let (reply_tx, reply_rx) = async_channel::unbounded();
            rt.update(|s, _| {
                let id = 100 + s.pending_delegations.len() as u64;
                let prompt = "read something".into();
                s.handle_mcp_ask_agent(id, target.into(), prompt, cwd, None, false, reply_tx);
            });
            match reply_rx.try_recv() {
                Ok(reply) => Err(reply.expect_err("no agent has answered")),
                // Started: the agent on the new connection answers later.
                Err(_) => {
                    let opened = rt.state.connections.last().unwrap();
                    assert!(opened.delegated);
                    let (id, cwd) = (opened.id, opened.cwd.clone());
                    rt.update(|s, _| s.active_connection_id = id);
                    Ok(cwd)
                }
            }
        };
        let outside = project.parent().unwrap().to_path_buf();
        assert_eq!(ask("no-tools", Some(outside.clone())), Ok(outside.clone()));
        // That connection has the focus now, but its folder is not the user's.
        assert_eq!(ask("tools-1", None), Ok(project.clone()));

        let refused = ask("tools-2", Some(outside)).unwrap_err();
        assert!(refused.contains("Local tools"), "{refused}");
        assert!(ask("tools-2", Some(project.join("src/../.."))).is_err());
        assert!(ask("tools-2", Some(project.join("missing/../../.."))).is_err());
        let inside = project.join("src");
        assert_eq!(ask("tools-2", Some(inside.clone())), Ok(inside));
    }

    /// A folder that another agent has named for an agent without Local tools does not become open
    /// when the connection is used for one that has them.
    #[test]
    fn a_delegated_connection_does_not_open_its_folder_to_local_tools_later() {
        use agentpool_core::services::agent::{AgentProfile, AgentRequest, AgentSource};

        let project = std::env::current_dir().unwrap();
        let outside = project.parent().unwrap().to_path_buf();
        let profile = |id: &str, local_tools| AgentProfile {
            id: id.into(),
            name: id.into(),
            icon_path: None,
            source: AgentSource::Remote {
                url: "ws://127.0.0.1:1".into(),
                bearer_token: None,
                headers: Default::default(),
            },
            default_config_options: Default::default(),
            meta: None,
            local_tools,
            local_tools_trust_agent: false,
            disabled: false,
            permissions: Default::default(),
            secret_keys: Vec::new(),
            bearer_token_in_keyring: false,
        };
        // The app with the connection of a delegation to `plain` in `outside`, which has the focus
        // and has ended.
        let delegated = || {
            let mut rt = make_runtime(demo::scene_full);
            let (request_tx, requests) = async_channel::unbounded();
            rt.update(|s, _| {
                let settings = s.settings_store.settings_mut();
                settings.workspace_mcp_allow_delegation = true;
                s.agent_profiles.upsert(profile("plain", false));
                s.agent_profiles.upsert(profile("tools", true));
                s.active_connection_mut().cwd = project.clone();
                let (reply_tx, _reply_rx) = async_channel::unbounded();
                let cwd = Some(outside.clone());
                s.handle_mcp_ask_agent(1, "plain".into(), "x".into(), cwd, None, false, reply_tx);
                let conn = s.connections.last_mut().unwrap();
                assert!(conn.delegated && conn.cwd == outside);
                conn.request_tx = request_tx;
                conn.status = ConnectionStatus::Disconnected;
                s.active_connection_id = conn.id;
            });
            (rt, requests)
        };
        let connected_in = |requests: &async_channel::Receiver<AgentRequest>| loop {
            if let AgentRequest::Connect { cwd, setup, .. } = requests.try_recv().unwrap() {
                break (cwd, setup.local_tools);
            }
        };

        // Without Local tools the folder stays.
        let (mut rt, requests) = delegated();
        rt.update(|s, _| s.reconnect_active());
        assert_eq!(connected_in(&requests), (outside.clone(), false));
        // They were turned on in the meantime.
        rt.update(|s, _| {
            s.agent_profiles.upsert(profile("plain", true));
            s.reconnect_active();
        });
        assert_eq!(connected_in(&requests), (project.clone(), true));

        let (mut rt, requests) = delegated();
        rt.update(|s, _| {
            s.agent_profiles.upsert(profile("plain", true));
            s.start_connection(s.active_connection_id);
        });
        assert_eq!(connected_in(&requests), (project.clone(), true));

        // Another agent is chosen for the connection.
        let (mut rt, requests) = delegated();
        rt.update(|s, _| s.connect_profile_by_id("tools"));
        assert_eq!(connected_in(&requests), (project.clone(), true));

        // The user's own connections are closed.
        let (mut rt, _requests) = delegated();
        rt.update(|s, _| {
            let own = s.connections.iter().filter(|c| !c.delegated);
            for id in own.map(|c| c.id).collect::<Vec<_>>() {
                s.connection_mut(id).unwrap().cwd = project.clone();
                s.close_connection(id);
            }
            assert_eq!(s.connections.len(), 1);
            let id = s.add_connection();
            assert_eq!(s.connection_mut(id).unwrap().cwd, project);
        });
    }

    #[test]
    fn sidebar_inline_rename_and_speech_resampler_work() {
        let mut rt = make_runtime(demo::scene_full);
        let (req_tx, req_rx) = async_channel::unbounded();
        rt.update(|s, _| {
            s.active_connection_mut().request_tx = req_tx;
            s.begin_rename_session("sess-001", "Old title");
            s.rename_input = rune::TextEdit::new("Renamed session");
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.renaming_session_id.as_deref(), Some("sess-001"));

        rt.update(|s, _| s.commit_rename_session());
        assert_eq!(rt.state.renaming_session_id, None);
        let req = req_rx.try_recv().expect("expected SetSessionTitle");
        assert!(matches!(
            req,
            agentpool_core::services::agent::AgentRequest::SetSessionTitle {
                ref session_id,
                ref title
            } if session_id == "sess-001" && title == "Renamed session"
        ));

        // Verify linear resampler (48 kHz -> 16 kHz = 1/3 sample count)
        let src = vec![0.5f32; 480];
        let pcm = speech::resample_to_pcm16(&src, 48_000, 16_000);
        assert_eq!(pcm.len(), 160);
        assert!(pcm.iter().all(|&s| (s - 16384).abs() <= 2));
    }

    #[test]
    fn sidebar_session_actions_menu_keeps_row_actions_available() {
        let mut rt = make_runtime(demo::scene_full);
        let ([x, y, w, h], _) = rt
            .presented("sess-actions-1-sess-arch")
            .expect("session actions button");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        assert!(
            rt.presented("sidebar-session-actions-1-sess-arch")
                .is_some()
        );
        let ([x, y, w, h], _) = rt
            .presented("sess-action-rename-1-sess-arch")
            .expect("Rename action");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.renaming_session_id.as_deref(), Some("sess-arch"));
    }

    #[test]
    fn activity_scene_renders_branching_timeline_graph() {
        let rt = make_runtime(demo::scene_activity);
        assert!(rt.presented("activity-panel").is_some());
        assert!(rt.presented("activity-branches").is_some());
        assert!(rt.presented("activity-rows").is_some());
    }

    #[test]
    fn sidebar_filter_cwd_toggle_filters_sessions_and_sends_list_request() {
        let mut rt = make_runtime(demo::scene_full);
        let (req_tx, req_rx) = async_channel::unbounded();
        rt.update(|s, _| {
            let conn = s.active_connection_mut();
            conn.request_tx = req_tx;
            conn.session_list.ensure_present(
                "sess-other-dir",
                std::path::Path::new("/tmp/other-eval-dir"),
                Some("Other folder run".into()),
            );
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("sess-row-1-sess-arch").is_some());
        assert!(rt.presented("sess-row-1-sess-other-dir").is_some());

        rt.update(|s, _| s.toggle_filter_cwd());
        // Step past the sidebar disclosure exit spring
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        assert!(rt.state.settings_store.settings().filter_sessions_by_cwd);
        assert!(rt.presented("sess-row-1-sess-arch").is_some());
        assert!(rt.presented("sess-row-1-sess-other-dir").is_none());

        let req = req_rx.try_recv().expect("expected ListSessions request");
        assert!(matches!(
            req,
            agentpool_core::services::agent::AgentRequest::ListSessions {
                filter_cwd: true,
                ..
            }
        ));

        rt.update(|s, _| s.toggle_filter_cwd());
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.settings_store.settings().filter_sessions_by_cwd);
        assert!(rt.presented("sess-row-1-sess-other-dir").is_some());
    }

    #[test]
    fn sidebar_agent_filter_does_not_change_composer_target() {
        let mut rt = make_runtime(demo::scene_full);
        let (claude_tx, claude_rx) = async_channel::unbounded();
        let (opencode_tx, opencode_rx) = async_channel::unbounded();
        rt.update(|s, _| {
            s.connection_mut(1).unwrap().request_tx = claude_tx;
            s.connection_mut(2).unwrap().request_tx = opencode_tx;
            s.connection_mut(2).unwrap().session_list.ensure_present(
                "sess-opencode",
                std::path::Path::new("/workspace/rune-spike"),
                Some("OpenCode session".into()),
            );
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("sess-row-1-sess-arch").is_some());
        assert!(rt.presented("sess-row-2-sess-opencode").is_some());

        let ([x, y, w, h], _) = rt.presented("conn-filter-button").expect("filter button");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        let ([x, y, w, h], _) = rt
            .presented("conn-filter-option-2")
            .expect("OpenCode filter option");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }

        assert_eq!(rt.state.sidebar_connection_filter_id, Some(2));
        assert_eq!(rt.state.active_connection_id, 1);
        assert!(rt.presented("sess-row-2-sess-opencode").is_some());
        assert!(rt.presented("sess-row-1-sess-arch").is_none());

        rt.update(|s, _| s.create_new_session());
        assert!(matches!(
            claude_rx.try_recv(),
            Ok(agentpool_core::services::agent::AgentRequest::NewSession { .. })
        ));
        assert!(opencode_rx.try_recv().is_err());

        // Returning to All agents shows both lists. Opening the other agent's
        // session routes its native ID to that agent, not the composer target.
        let ([x, y, w, h], _) = rt.presented("conn-filter-button").expect("filter button");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        let ([x, y, w, h], _) = rt
            .presented("conn-filter-option-all")
            .expect("All agents option");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        assert_eq!(rt.state.sidebar_connection_filter_id, None);
        assert_eq!(rt.state.active_connection_id, 1);
        assert!(rt.presented("sess-row-1-sess-arch").is_some());
        let ([x, y, w, h], _) = rt
            .presented("sess-row-2-sess-opencode")
            .expect("OpenCode session in combined list");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.active_connection_id, 2);
        assert!(matches!(
            opencode_rx.try_recv(),
            Ok(agentpool_core::services::agent::AgentRequest::ResumeSession { session_id, .. })
                if session_id == "sess-opencode"
        ));
        assert!(claude_rx.try_recv().is_err());
    }

    #[test]
    fn single_pane_renders_zero_tab_strip_chrome() {
        let rt = make_runtime(demo::scene_full);
        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert!(rt.state.workspace.is_zero_chrome());
        assert!(rt.presented("pane-header-1").is_none());
        assert!(rt.presented("pane-tabs-1").is_none());
        assert!(rt.presented("composer-box").is_some());
    }

    #[test]
    fn split_pane_renders_distinct_transcripts_and_independent_composers() {
        let mut rt = make_runtime(demo::scene_split);
        let (req_tx, req_rx) = async_channel::unbounded();
        rt.update(|s, _| s.connection_mut(1).unwrap().request_tx = req_tx);
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.workspace.pane_count(), 2);
        assert!(!rt.state.workspace.is_zero_chrome());
        let ([x1, _, w1, _], _) = rt.presented("workspace-pane-1").expect("pane 1");
        let ([x2, _, w2, _], _) = rt.presented("workspace-pane-2").expect("pane 2");
        assert!(
            x2 >= x1 + w1 - 1.0,
            "pane 2 should sit to the right of pane 1"
        );
        assert!(w1 > 200.0 && w2 > 200.0, "both panes have usable width");

        assert!(rt.presented("pane-header-1").is_some());
        assert!(rt.presented("pane-header-2").is_some());
        assert!(rt.presented("composer-box").is_some());
        assert!(rt.presented("p2-composer-box").is_some());

        // Distinct scroll keys so the two panes keep independent scroll state.
        let t1 = rt.state.pane_target(1);
        let t2 = rt.state.pane_target(2);
        assert_eq!(t1.session_id.as_deref(), Some("sess-arch"));
        assert_eq!(t2.session_id.as_deref(), Some("sess-mcp"));
        assert_ne!(t1.scroll_key(&rt.state), t2.scroll_key(&rt.state));

        // Typing & submitting in pane 2's composer sends to `sess-mcp` without touching `sess-arch`.
        let pane1_entries_before = rt
            .state
            .connection_mut(1)
            .unwrap()
            .open_sessions
            .get("sess-arch")
            .unwrap()
            .thread
            .entries()
            .len();
        rt.update(|s, _| {
            let t2 = s.pane_target(2);
            t2.session_mut(s).composer = rune::TextEdit::new("Follow up in split pane");
        });
        rt.frame(1.0 / 60.0);
        let ([sx, sy, sw, sh], _) = rt.presented("p2-composer-submit").expect("pane 2 send btn");
        rt.pointer_move(sx + sw / 2.0, sy + sh / 2.0);
        rt.pointer_down(sx + sw / 2.0, sy + sh / 2.0);
        rt.pointer_up(sx + sw / 2.0, sy + sh / 2.0);
        rt.frame(1.0 / 60.0);

        let req = req_rx
            .try_recv()
            .expect("expected Prompt request from pane 2");
        assert!(matches!(
            req,
            agentpool_core::services::agent::AgentRequest::Prompt {
                session_id: Some(sid),
                ref content,
                ..
            } if sid == "sess-mcp" && content == "Follow up in split pane"
        ));
        let pane1_entries_after = rt
            .state
            .connection_mut(1)
            .unwrap()
            .open_sessions
            .get("sess-arch")
            .unwrap()
            .thread
            .entries()
            .len();
        assert_eq!(pane1_entries_before, pane1_entries_after);
    }

    #[test]
    fn clicking_second_pane_focuses_it_and_closing_collapses_to_zero_chrome() {
        let mut rt = make_runtime(demo::scene_split);
        // Focus pane 1 explicitly, then click into pane 2 and verify focus transfers.
        rt.update(|s, _| s.focus_pane(1));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.focused_pane, 1);
        assert_eq!(
            rt.state.active_connection().active_session_id.as_deref(),
            Some("sess-arch")
        );

        let ([x2, y2, w2, h2], _) = rt.presented("p2-composer-box").expect("pane 2 composer");
        rt.pointer_move(x2 + w2 / 2.0, y2 + h2 / 2.0);
        rt.pointer_down(x2 + w2 / 2.0, y2 + h2 / 2.0);
        rt.pointer_up(x2 + w2 / 2.0, y2 + h2 / 2.0);
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.workspace.focused_pane, 2);
        assert_eq!(
            rt.state.active_connection().active_session_id.as_deref(),
            Some("sess-mcp")
        );

        // Close active tab via Cmd/Ctrl+W -> collapses back to single-pane zero-chrome mode.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('w'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }

        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert_eq!(rt.state.workspace.focused_pane, 1);
        assert!(rt.state.workspace.is_zero_chrome());
        assert!(rt.presented("pane-header-1").is_none());
        assert!(rt.presented("workspace-pane-2").is_none());
        assert_eq!(
            rt.state.active_connection().active_session_id.as_deref(),
            Some("sess-arch")
        );
    }

    #[test]
    fn workspace_mcp_open_split_session_opens_side_by_side_pane() {
        let mut rt = make_runtime(demo::scene_full);
        assert_eq!(rt.state.workspace.pane_count(), 1);

        let action =
            agentpool_core::services::workspace_mcp::WorkspaceMcpAction::OpenSplitSession {
                connection_id: Some(1),
                session_id: "sess-mcp".into(),
            };
        rt.state
            .inbox_tx
            .try_send(worker::UiInboxEvent::WorkspaceMcpAction(action))
            .unwrap();
        rt.update(|s, tx| {
            assert!(AppState::poll(s, 0.0, tx));
        });
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.workspace.pane_count(), 2);
        assert_eq!(
            rt.state.pane_target(1).session_id.as_deref(),
            Some("sess-arch")
        );
        let focused = rt.state.workspace.focused_pane;
        assert_ne!(focused, 1);
        assert_eq!(
            rt.state.pane_target(focused).session_id.as_deref(),
            Some("sess-mcp")
        );
        assert!(rt.presented("workspace-pane-1").is_some());
        assert!(rt.presented(&format!("workspace-pane-{focused}")).is_some());
    }

    #[test]
    fn keyboard_shortcuts_split_horizontally_vertically_and_close() {
        let mut rt = make_runtime(demo::scene_full);
        assert_eq!(rt.state.workspace.pane_count(), 1);

        // Cmd/Ctrl+\ splits horizontally
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('\\'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane_count(), 2);

        // Cmd/Ctrl+Shift+\ splits vertically
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('\\'),
                mods: rune::Mods {
                    shift: true,
                    ..rune::Mods::default()
                },
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane_count(), 3);

        // Closing twice with Cmd/Ctrl+W returns to single-pane zero-chrome mode
        for _ in 0..2 {
            rt.update(|s, tx| {
                let ev = rune::KeyEvent {
                    key: rune::Key::Command('w'),
                    mods: rune::Mods::default(),
                };
                assert!(AppState::on_key(s, &ev, tx));
            });
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert!(rt.state.workspace.is_zero_chrome());
    }

    #[test]
    fn opening_file_tab_renders_alongside_chat_deduplicates_and_renders_excalidraw() {
        let mut rt = make_runtime(demo::scene_full);
        assert_eq!(rt.state.workspace.pane_count(), 1);

        // Open a real workspace file via `open_file_in_tab` (splits beside chat).
        let cargo_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        rt.update(|s, _| {
            s.open_file_in_tab(cargo_path.clone(), true);
        });
        rt.frame(1.0 / 60.0);
        let pane_id = rt.state.workspace.focused_pane;

        assert_eq!(rt.state.workspace.pane_count(), 2);
        assert_ne!(pane_id, 1);
        let tab_id = rt
            .state
            .workspace
            .pane(pane_id)
            .and_then(|g| g.active_tab_id())
            .expect("active file tab id");
        assert!(rt.presented("composer-box").is_some(), "chat stays visible");
        assert!(
            rt.presented(&format!("file-tab-p{pane_id}-t{tab_id}"))
                .is_some(),
            "file tab mounts"
        );
        assert!(
            rt.presented(&format!(
                "file-tab-code-p{pane_id}-t{tab_id}:{}",
                cargo_path.display()
            ))
            .is_some(),
            "CodeView mounts file content"
        );

        // Opening the same file again (including via a non-canonical relative/dot path)
        // deduplicates and focuses the existing tab instead of adding a duplicate.
        let dot_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".")
            .join("Cargo.toml");
        rt.update(|s, _| {
            s.focus_pane(1);
            let reused = s.open_file_in_tab(dot_path, true);
            assert_eq!(reused, pane_id);
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane_count(), 2);
        assert_eq!(rt.state.workspace.focused_pane, pane_id);
        assert_eq!(rt.state.workspace.pane(pane_id).unwrap().tabs.len(), 1);

        // Opening an `.excalidraw` file tab renders its vector sketch in the same artifact pane.
        let sketch_path = std::path::PathBuf::from("/workspace/agentpool-rs/docs/flow.excalidraw");
        let flow_elements =
            excalidraw_core::core::mermaid::mermaid_elements("flowchart LR\n  A[Chat] --> B[Tab]")
                .unwrap_or_default();
        let sketch_json = serde_json::json!({
            "type": "excalidraw",
            "version": 2,
            "elements": flow_elements,
            "appState": { "viewBackgroundColor": "#ffffff" },
            "files": {},
        })
        .to_string();
        rt.update(|s, _| {
            let opened = s.open_file_in_tab(sketch_path.clone(), true);
            assert_eq!(opened, pane_id);
            s.file_previews.insert(
                sketch_path.clone(),
                state::FileViewerState {
                    path: sketch_path,
                    language: "json",
                    content: Some(sketch_json),
                    truncated: false,
                    error: None,
                    loading: false,
                },
            );
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane(pane_id).unwrap().tabs.len(), 2);
        let sketch_tab_id = rt
            .state
            .workspace
            .pane(pane_id)
            .and_then(|g| g.active_tab_id())
            .expect("active sketch tab id");
        assert!(
            rt.presented(&format!("tab-sketch-p{pane_id}-t{sketch_tab_id}"))
                .is_some(),
            "Excalidraw file tab renders vector sketch"
        );
    }

    #[test]
    fn opening_diff_tab_renders_diff_view_toggles_mode_and_closes_with_cmd_w() {
        let mut rt = make_runtime(demo::scene_full);
        assert_eq!(rt.state.workspace.pane_count(), 1);

        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 pub fn greet() -> &'static str {
-    \"hello\"
+    \"hello, workspace\"
 }
+// trailing note
";
        rt.update(|s, _| {
            s.open_diff_in_tab("Diff · src/lib.rs".into(), patch.into(), true);
        });
        rt.frame(1.0 / 60.0);
        let pane_id = rt.state.workspace.focused_pane;

        assert_eq!(rt.state.workspace.pane_count(), 2);
        let tab_id = rt
            .state
            .workspace
            .pane(pane_id)
            .and_then(|g| g.active_tab_id())
            .expect("active diff tab id");
        assert!(
            rt.presented(&format!("diff-tab-view-p{pane_id}-t{tab_id}"))
                .is_some(),
            "DiffView mounts inside diff tab"
        );

        // Toggle Unified <-> Split via header button.
        let ([x, y, w, h], _) = rt
            .presented(&format!("diff-tab-mode-p{pane_id}-t{tab_id}"))
            .expect("diff mode toggle button");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.workspace.diff_state(pane_id, tab_id).mode(),
            rune_kit::diff::DiffMode::Split
        );

        // Close diff tab via Cmd/Ctrl+W -> collapses back to single-pane zero-chrome mode.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('w'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert!(rt.state.workspace.is_zero_chrome());
        assert!(
            rt.presented(&format!("diff-tab-p{pane_id}-t{tab_id}"))
                .is_none()
        );
    }

    #[test]
    fn opening_media_tab_renders_image_viewer_and_closes_cleanly() {
        let mut rt = make_runtime(demo::scene_full);
        assert_eq!(rt.state.workspace.pane_count(), 1);

        rt.update(|s, _| {
            let bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(demo::DEMO_PNG);
            let image = s.image_cache.load(std::sync::Arc::clone(&bytes));
            s.open_media_in_tab("diagram.png".into(), image, Some(bytes), true);
        });
        rt.frame(1.0 / 60.0);
        let pane_id = rt.state.workspace.focused_pane;

        assert_eq!(rt.state.workspace.pane_count(), 2);
        let tab_id = rt
            .state
            .workspace
            .pane(pane_id)
            .and_then(|g| g.active_tab_id())
            .expect("active media tab id");
        assert!(
            rt.presented(&format!("media-tab-p{pane_id}-t{tab_id}"))
                .is_some(),
            "media tab mounts"
        );
        assert!(
            rt.presented(&format!("media-tab-surface-p{pane_id}-t{tab_id}"))
                .is_some(),
            "ImagePane zoom surface mounts"
        );
        assert!(
            rt.presented(&format!("media-save-p{pane_id}-t{tab_id}"))
                .is_some(),
            "Save button mounts when bytes are present"
        );

        // Close media tab via Cmd/Ctrl+W -> collapses back to single-pane zero-chrome mode.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('w'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }
        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert!(rt.state.workspace.is_zero_chrome());
        assert!(
            rt.presented(&format!("media-tab-p{pane_id}-t{tab_id}"))
                .is_none()
        );
    }

    #[test]
    fn dragging_tab_splits_pane_and_merges_back_across_panes() {
        let mut rt = make_runtime(demo::scene_full);
        let cargo_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        rt.update(|s, _| {
            s.open_file_in_tab(cargo_path.clone(), false);
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert_eq!(rt.state.workspace.pane(1).unwrap().tabs.len(), 2);
        let tab2_id = rt.state.workspace.pane(1).unwrap().tab_ids[1];
        let tab2_key = format!("t-p1-t{tab2_id}");

        let ([tx, ty, tw, th], _) = rt.presented(&tab2_key).expect("second tab pill mounted");
        let ([px, py, pw, ph], _) = rt.presented("workspace-pane-1").expect("pane 1 mounted");

        // Drag tab 2 onto pane 1's right leaf edge (inside leaf band, away from 20px outer band).
        let drop_x = px + pw - 50.0;
        let drop_y = py + ph * 0.5;
        rt.pointer_move(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_down(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_move(drop_x - 20.0, drop_y);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(drop_x, drop_y);
        rt.frame(1.0 / 60.0);

        assert!(rt.is_app_dragging(), "tab drag should start app drag");
        assert!(
            rt.presented("workspace-dock-preview").is_some(),
            "dock drop preview should mount while hovering right edge"
        );
        assert!(
            rt.live_only_warnings().is_empty(),
            "hovering dock during drag should not emit live_only warnings: {:?}",
            rt.live_only_warnings()
        );

        rt.pointer_up(drop_x, drop_y);
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }

        assert!(!rt.is_app_dragging());
        assert_eq!(
            rt.state.workspace.pane_count(),
            2,
            "dropping torn-off tab on right edge should create a split pane"
        );
        let new_pane = rt.state.workspace.focused_pane;
        assert_ne!(new_pane, 1);
        assert_eq!(rt.state.workspace.pane(1).unwrap().tabs.len(), 1);
        assert_eq!(rt.state.workspace.pane(new_pane).unwrap().tabs.len(), 1);
        assert!(matches!(
            rt.state.workspace.pane(new_pane).unwrap().active_tab(),
            Some(state::WorkspaceTab::File { .. })
        ));

        // Dragging that lone tab back onto pane 1's TabStrip merges it back into a single pane.
        let moved_tab_id = rt.state.workspace.pane(new_pane).unwrap().tab_ids[0];
        let moved_tab_key = format!("t-p{new_pane}-t{moved_tab_id}");
        let ([mx, my, mw, mh], _) = rt
            .presented(&moved_tab_key)
            .expect("moved tab pill mounted");
        let ([sx, sy, sw, sh], _) = rt
            .presented("pane-tabs-1")
            .expect("pane 1 tab strip mounted");
        let strip_drop_x = sx + sw * 0.5;
        let strip_drop_y = sy + sh * 0.5;

        rt.pointer_move(mx + mw * 0.5, my + mh * 0.5);
        rt.pointer_down(mx + mw * 0.5, my + mh * 0.5);
        rt.pointer_move(strip_drop_x, strip_drop_y);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(strip_drop_x + 4.0, strip_drop_y);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(strip_drop_x + 4.0, strip_drop_y);
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }

        assert_eq!(
            rt.state.workspace.pane_count(),
            1,
            "dropping last tab onto another pane's TabStrip should collapse source pane"
        );
        assert_eq!(rt.state.workspace.focused_pane, 1);
        assert_eq!(rt.state.workspace.pane(1).unwrap().tabs.len(), 2);
    }

    #[test]
    fn dragging_sidebar_session_onto_dock_splits_workspace() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| {
            s.connection_mut(2).unwrap().session_list.ensure_present(
                "sess-opencode",
                std::path::Path::new("/workspace/rune-spike"),
                Some("OpenCode session".into()),
            );
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane_count(), 1);

        let ([rx, ry, rw, rh], _) = rt
            .presented("sess-row-2-sess-opencode")
            .expect("second agent sidebar session row mounted");
        let ([px, py, pw, ph], _) = rt.presented("workspace-pane-1").expect("pane 1 mounted");

        let drop_x = px + pw - 50.0;
        let drop_y = py + ph * 0.5;

        rt.pointer_move(rx + rw * 0.5, ry + rh * 0.5);
        rt.pointer_down(rx + rw * 0.5, ry + rh * 0.5);
        rt.pointer_move(drop_x - 20.0, drop_y);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(drop_x, drop_y);
        rt.frame(1.0 / 60.0);

        assert!(
            rt.is_app_dragging(),
            "sidebar row drag should start app drag"
        );
        assert!(
            rt.presented("workspace-dock-preview").is_some(),
            "dock preview should mount when dragging sidebar session over pane edge"
        );
        assert!(
            rt.live_only_warnings().is_empty(),
            "sidebar drag hover should not emit live_only warnings: {:?}",
            rt.live_only_warnings()
        );

        rt.pointer_up(drop_x, drop_y);
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }

        assert_eq!(rt.state.workspace.pane_count(), 2);
        let new_pane = rt.state.workspace.focused_pane;
        assert_ne!(new_pane, 1);
        assert!(matches!(
            rt.state.workspace.pane(new_pane).unwrap().active_tab(),
            Some(state::WorkspaceTab::Session {
                connection_id: 2,
                session_id: Some(sid),
                ..
            }) if sid == "sess-opencode"
        ));
    }

    #[test]
    fn maximize_restore_pane_and_cmd_number_focus_shortcuts() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| {
            s.split_pane(1, rune_kit::DockAxis::Horizontal);
        });
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }

        assert_eq!(rt.state.workspace.pane_count(), 2);
        let panes: Vec<_> = rt
            .state
            .workspace
            .layout
            .panes()
            .into_iter()
            .copied()
            .collect();
        assert_eq!(panes.len(), 2);
        let pane_1 = panes[0];
        let pane_2 = panes[1];

        // Cmd/Ctrl+1 and Cmd/Ctrl+2 focus panes in leaf order.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('1'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        assert_eq!(rt.state.workspace.focused_pane, pane_1);
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('2'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        assert_eq!(rt.state.workspace.focused_pane, pane_2);
        rt.frame(1.0 / 60.0);

        // Click maximize button on pane 2 -> pane 1 unmounts, pane 2 fills dock width.
        let ([dx, _, dw, _], _) = rt.presented("workspace-dock").expect("dock mounted");
        let ([mx, my, mw, mh], _) = rt
            .presented(&format!("pane-maximize-{pane_2}"))
            .expect("maximize button mounted");
        rt.pointer_move(mx + mw * 0.5, my + mh * 0.5);
        rt.pointer_down(mx + mw * 0.5, my + mh * 0.5);
        rt.pointer_up(mx + mw * 0.5, my + mh * 0.5);
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }

        assert!(rt.state.workspace.is_maximized());
        assert!(rt.state.workspace.is_pane_maximized(pane_2));
        assert_eq!(rt.state.workspace.pane_count(), 2);
        assert!(
            rt.presented(&format!("workspace-pane-{pane_1}")).is_none(),
            "non-maximized sibling pane should unmount while maximized"
        );
        let ([p2x, _, p2w, _], _) = rt
            .presented(&format!("workspace-pane-{pane_2}"))
            .expect("maximized pane mounted");
        assert!(
            (p2x - dx).abs() <= 2.0 && (p2w - dw).abs() <= 2.0,
            "maximized pane ({p2x}, {p2w}) should fill dock ({dx}, {dw})"
        );

        // Escape restores maximized pane cleanly.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Escape,
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
        assert!(!rt.state.workspace.is_maximized());
        assert!(rt.presented(&format!("workspace-pane-{pane_1}")).is_some());
        assert!(rt.presented(&format!("workspace-pane-{pane_2}")).is_some());

        // Cmd/Ctrl+Shift+Z toggles maximize on and off.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('z'),
                mods: rune::Mods {
                    shift: true,
                    ..rune::Mods::default()
                },
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.workspace.is_pane_maximized(pane_2));

        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('z'),
                mods: rune::Mods {
                    shift: true,
                    ..rune::Mods::default()
                },
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.workspace.is_maximized());
    }

    #[test]
    fn workspace_layout_persists_and_restores_splits_ratios_and_tabs() {
        let mut s = AppState::init();
        s.demo_mode = false;
        s.connection_mut(1).unwrap().active_profile_id = Some("claude-code".into());

        // Default single-pane zero-chrome workspace produces no saved layout blob.
        assert_eq!(s.snapshot_workspace_layout(), None);

        // Split, adjust ratio, open an existing file + a missing file + a diff, and maximize pane 2.
        let pane_2 = s.split_pane(1, rune_kit::DockAxis::Horizontal);
        s.workspace
            .set_ratio(&rune_kit::shell::DockPath::root(), 0.62);
        let cargo_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let missing_path = std::path::PathBuf::from("/nonexistent-agentpool-phase4-test/ghost.rs");
        s.open_file_in_tab(cargo_path.clone(), false);
        s.open_file_in_tab(missing_path, false);
        s.open_diff_in_tab(
            "Diff · src/lib.rs".into(),
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-a\n+b\n".into(),
            false,
        );
        assert!(s.toggle_maximize_pane(pane_2));
        s.sync_workspace_layout_to_settings();

        let serialized =
            serde_json::to_string(s.settings_store.settings()).expect("serialize AppSettings");
        let restored_settings: agentpool_core::settings::AppSettings =
            serde_json::from_str(&serialized).expect("deserialize AppSettings");
        assert!(restored_settings.workspace_layout.is_some());

        // Simulate a fresh startup with the saved layout in settings.json.
        let mut fresh = AppState::init();
        fresh.demo_mode = false;
        fresh.connection_mut(1).unwrap().active_profile_id = Some("claude-code".into());
        fresh.settings_store.settings_mut().workspace_layout =
            restored_settings.workspace_layout.clone();
        fresh.restore_saved_workspace_layout();

        assert_eq!(fresh.workspace.pane_count(), 2);
        assert!(fresh.workspace.is_pane_maximized(pane_2));
        assert_eq!(fresh.workspace.focused_pane, pane_2);
        let root_ratio = fresh
            .workspace
            .layout
            .split_ratio(&[])
            .expect("restored root split ratio");
        assert!(
            (root_ratio - 0.62).abs() < 0.002,
            "restored ratio {root_ratio} should match saved 0.62"
        );

        let group_2 = fresh.workspace.pane(pane_2).expect("restored pane 2");
        // Session + Cargo.toml + Diff survived; missing ghost.rs was pruned cleanly.
        assert_eq!(group_2.tabs.len(), 3);
        assert!(matches!(
            group_2.active_tab(),
            Some(state::WorkspaceTab::Diff { title, .. }) if title == "Diff · src/lib.rs"
        ));
        assert!(
            fresh
                .file_previews
                .get(&cargo_path)
                .and_then(|v| v.content.as_deref())
                .is_some(),
            "restored file tab should preload its preview content"
        );
    }

    #[test]
    fn tab_cycling_shortcuts_and_drag_preview_labels() {
        let mut rt = make_runtime(demo::scene_full);
        let cargo_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        rt.update(|s, _| {
            s.open_file_in_tab(cargo_path.clone(), false);
            s.open_diff_in_tab(
                "Diff · Cargo.toml".into(),
                "--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1 +1 @@\n-a\n+b\n".into(),
                false,
            );
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert_eq!(rt.state.workspace.pane(1).unwrap().tabs.len(), 3);
        assert_eq!(rt.state.workspace.pane(1).unwrap().active, 2);

        // Ctrl+Tab wraps forward 2 -> 0.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Tab,
                mods: rune::Mods {
                    ctrl: true,
                    ..rune::Mods::default()
                },
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        assert_eq!(rt.state.workspace.pane(1).unwrap().active, 0);

        // Cmd/Ctrl+Shift+] advances 0 -> 1.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('}'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        assert_eq!(rt.state.workspace.pane(1).unwrap().active, 1);

        // Ctrl+Shift+Tab goes back 1 -> 0.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Tab,
                mods: rune::Mods {
                    ctrl: true,
                    shift: true,
                    ..rune::Mods::default()
                },
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        assert_eq!(rt.state.workspace.pane(1).unwrap().active, 0);

        // Cmd/Ctrl+Shift+[ wraps backward 0 -> 2.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('{'),
                mods: rune::Mods::default(),
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        assert_eq!(rt.state.workspace.pane(1).unwrap().active, 2);

        // Starting a tab drag carries the tab's title as the drag preview label.
        let tab2_id = rt.state.workspace.pane(1).unwrap().tab_ids[1];
        let ([tx, ty, tw, th], _) = rt
            .presented(&format!("t-p1-t{tab2_id}"))
            .expect("second tab pill mounted");
        rt.pointer_move(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_down(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_move(tx + tw * 0.5 + 30.0, ty + th * 0.5 + 30.0);
        rt.frame(1.0 / 60.0);
        let mut preview_label = None;
        rt.update(|_, tx| {
            preview_label = tx
                .active_app_drag()
                .and_then(|info| info.preview_label().map(str::to_string));
        });
        assert_eq!(preview_label.as_deref(), Some("Cargo.toml"));
        rt.pointer_up(tx + tw * 0.5 + 30.0, ty + th * 0.5 + 30.0);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn inspector_git_offers_open_in_tab_and_open_in_split() {
        let mut rt = make_runtime(demo::scene_full);
        let cargo_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        rt.update(|s, _| {
            use agentpool_core::thread::git_workspace::{
                ChangedFileDiff, DiffLine, DiffLineKind, GitChangesSnapshot, GitFileStatus,
            };
            s.inspector_tab = state::InspectorTab::GitChanges;
            s.inspector_pane.set_open(true);
            s.git_changes = Some(GitChangesSnapshot {
                is_git_repo: true,
                branch: Some("main".into()),
                total_additions: 1,
                total_deletions: 1,
                files: vec![ChangedFileDiff {
                    rel_path: std::path::PathBuf::from("Cargo.toml"),
                    abs_path: cargo_path.clone(),
                    status: GitFileStatus::Modified,
                    additions: 1,
                    deletions: 1,
                    truncated: false,
                    is_binary: false,
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Hunk,
                            text: "@@ -1 +1 @@".into(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Removed,
                            text: "-version = \"0.1.0\"".into(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Added,
                            text: "+version = \"0.2.0\"".into(),
                        },
                    ],
                }],
            });
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }

        assert!(rt.presented("git-file-open-file-0").is_some());
        let ([tx, ty, tw, th], _) = rt
            .presented("git-file-open-diff-0")
            .expect("open diff in tab button mounted");
        let ([sx, sy, sw, sh], _) = rt
            .presented("git-file-open-diff-split-0")
            .expect("open diff in split button mounted");

        // Clicking "Open diff in tab" opens inside pane 1 without splitting.
        rt.pointer_move(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_down(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_up(tx + tw * 0.5, ty + th * 0.5);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert_eq!(rt.state.workspace.pane(1).unwrap().tabs.len(), 2);

        // Close that tab, then click "Open diff in split" -> opens in a second split pane.
        rt.update(|s, _| {
            assert!(s.close_active_tab_in_focused_pane());
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert_eq!(rt.state.workspace.pane(1).unwrap().tabs.len(), 1);

        rt.pointer_move(sx + sw * 0.5, sy + sh * 0.5);
        rt.pointer_down(sx + sw * 0.5, sy + sh * 0.5);
        rt.pointer_up(sx + sw * 0.5, sy + sh * 0.5);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.workspace.pane_count(), 2);
    }

    #[test]
    fn toolbar_sidebar_and_tabstrip_open_second_chat_in_one_click() {
        let mut rt = make_runtime(demo::scene_full);
        let (req_tx, req_rx) = async_channel::unbounded();
        rt.update(|s, _| {
            s.connection_mut(1).unwrap().request_tx = req_tx;
        });
        assert_eq!(rt.state.workspace.pane_count(), 1);
        assert!(rt.state.workspace.is_zero_chrome());

        // 1. Click the top-toolbar Split button (`tb-split`) — visible even in zero-chrome mode.
        let ([tx, ty, tw, th], _) = rt
            .presented("tb-split")
            .expect("toolbar split button mounted in zero-chrome mode");
        rt.pointer_move(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_down(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_up(tx + tw * 0.5, ty + th * 0.5);
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.workspace.pane_count(), 2);
        let pane_2 = rt.state.workspace.focused_pane;
        assert_ne!(pane_2, 1);
        assert!(matches!(
            req_rx.try_recv(),
            Ok(agentpool_core::services::agent::AgentRequest::NewSession { .. })
        ));

        // Simulate agent returning `SessionCreated("sess-second")` while user clicked back to pane 1:
        // pane 2's waiting tab should still bind to `sess-second` without touching pane 1!
        rt.update(|s, _| {
            s.focus_pane(1);
            s.handle_agent_events_for(
                1,
                vec![
                    agentpool_core::services::agent::AgentEvent::SessionCreated {
                        session_id: "sess-second".into(),
                        cwd: Some(std::path::PathBuf::from("/workspace/agentpool-rs")),
                        config_options: Vec::new(),
                        available_commands: Vec::new(),
                        delegation_id: None,
                    },
                ],
            );
        });
        rt.frame(1.0 / 60.0);

        assert!(matches!(
            rt.state.workspace.pane(1).unwrap().active_tab(),
            Some(state::WorkspaceTab::Session {
                session_id: Some(sid),
                ..
            }) if sid == "sess-arch"
        ));
        assert!(matches!(
            rt.state.workspace.pane(pane_2).unwrap().active_tab(),
            Some(state::WorkspaceTab::Session {
                session_id: Some(sid),
                ..
            }) if sid == "sess-second"
        ));

        // 2. Click the `+` trailing button on pane 2's TabStrip -> appends a new chat tab.
        let ([nx, ny, nw, nh], _) = rt
            .presented(&format!("pane-new-tab-{pane_2}"))
            .expect("tab strip + button mounted");
        rt.pointer_move(nx + nw * 0.5, ny + nh * 0.5);
        rt.pointer_down(nx + nw * 0.5, ny + nh * 0.5);
        rt.pointer_up(nx + nw * 0.5, ny + nh * 0.5);
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.workspace.pane(pane_2).unwrap().tabs.len(), 2);
        assert!(matches!(
            req_rx.try_recv(),
            Ok(agentpool_core::services::agent::AgentRequest::NewSession { .. })
        ));

        // 3. Sidebar header also exposes the 1-click "New session in split" button.
        assert!(rt.presented("sidebar-new-split-btn").is_some());
    }

    #[test]
    fn resuming_session_shows_loading_skeleton_then_replaying_indicator_then_clears() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| {
            s.connection_mut(1).unwrap().session_list.ensure_present(
                "sess-long-history",
                std::path::Path::new("/workspace/agentpool-rs"),
                Some("Long Refactor Thread".into()),
            );
            s.resume_or_switch_session("sess-long-history");
        });
        rt.frame(1.0 / 60.0);

        // Immediately upon resuming an unloaded session, the skeleton + spinner mounts instead of empty state.
        assert!(
            rt.presented("transcript-loading").is_some(),
            "loading skeleton should mount immediately while waiting for replay"
        );
        assert!(rt.presented("transcript-empty").is_none());

        // As history entries stream in before ReplayComplete, entries render alongside the bottom progress row.
        rt.update(|s, _| {
            s.handle_agent_events_for(
                1,
                vec![agentpool_core::services::agent::AgentEvent::SessionEvent {
                    session_id: "sess-long-history".into(),
                    event: Box::new(
                        agentpool_core::services::agent::AgentEvent::UserMessagePatch {
                            message_id: "u-1".into(),
                            content: agentpool_core::services::agent::FieldPatch::Set(
                                "Earlier prompt".into(),
                            ),
                        },
                    ),
                }],
            );
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }

        assert!(rt.presented("transcript-loading").is_none());
        assert!(
            rt.presented("transcript-replaying").is_some(),
            "bottom loading progress row should mount while replaying entries"
        );

        // Once ReplayComplete arrives, the loading indicator clears cleanly.
        rt.update(|s, _| {
            s.handle_agent_events_for(
                1,
                vec![agentpool_core::services::agent::AgentEvent::SessionEvent {
                    session_id: "sess-long-history".into(),
                    event: Box::new(agentpool_core::services::agent::AgentEvent::ReplayComplete),
                }],
            );
        });
        for _ in 0..30 {
            rt.frame(1.0 / 30.0);
        }

        assert!(rt.presented("transcript-loading").is_none());
        assert!(rt.presented("transcript-replaying").is_none());
    }

    #[test]
    fn overview_renders_synced_telemetry_phase_transition_trace_modes_and_transcript_switch() {
        // 1. Completed multi-turn session renders Overview with Latest Answer + Changed Files + Telemetry.
        let mut rt = make_runtime(demo::scene_overview);
        assert_eq!(
            rt.state.active_session().view_mode,
            agentpool_core::settings::ChatViewMode::Overview
        );
        assert!(rt.presented("overview-telemetry-band").is_some());
        assert!(rt.presented("overview-completed-hero").is_some());
        assert!(rt.presented("overview-answer-card").is_some());
        assert!(rt.presented("overview-changed-files").is_some());
        assert!(rt.presented("overview-trace-panel").is_some());
        assert!(rt.presented("overview-wf-rows").is_some());
        // Bottom duplicate turn-strip is omitted while Overview's synced top strip is active.
        assert!(rt.presented("turn-strip-wrap").is_none());

        // 2. Toggle Waterfall -> Graph inside the trace panel.
        let ([gx, gy, gw, gh], _) = rt
            .presented("overview-trace-graph")
            .expect("Graph trace button mounted");
        rt.pointer_move(gx + gw * 0.5, gy + gh * 0.5);
        rt.pointer_down(gx + gw * 0.5, gy + gh * 0.5);
        rt.pointer_up(gx + gw * 0.5, gy + gh * 0.5);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.active_session().overview_trace_mode,
            state::TraceViewMode::Graph
        );
        assert!(rt.presented("overview-graph-rows").is_some());

        // 3. Switch telemetry metric to Cost & Tokens.
        let ([cx, cy, cw, ch], _) = rt
            .presented("overview-metric-cost")
            .expect("Cost metric button mounted");
        rt.pointer_move(cx + cw * 0.5, cy + ch * 0.5);
        rt.pointer_down(cx + cw * 0.5, cy + ch * 0.5);
        rt.pointer_up(cx + cw * 0.5, cy + ch * 0.5);
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.active_session().overview_metric,
            state::TelemetryMetric::Cost
        );

        // 4. Step to previous turn via header Prev button, then return to Latest.
        let ([px, py, pw, ph], _) = rt
            .presented("overview-turn-prev")
            .expect("Prev turn button mounted");
        rt.pointer_move(px + pw * 0.5, py + ph * 0.5);
        rt.pointer_down(px + pw * 0.5, py + ph * 0.5);
        rt.pointer_up(px + pw * 0.5, py + ph * 0.5);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.active_session().overview_selected_turn.is_some());
        assert!(rt.presented("overview-turn-latest").is_some());

        // 5. Switch to Transcript mode via Cmd/Ctrl+Shift+O -> virtualized transcript mounts.
        rt.update(|s, tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Command('o'),
                mods: rune::Mods {
                    shift: true,
                    ..rune::Mods::default()
                },
            };
            assert!(AppState::on_key(s, &ev, tx));
        });
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.active_session().view_mode,
            agentpool_core::settings::ChatViewMode::Transcript
        );
        assert!(rt.presented("transcript-entries").is_some());

        // 6. Live running scene shows the Live Run Stage instead of an empty answer box.
        let rt_live = make_runtime(demo::scene_overview_running);
        assert!(rt_live.presented("overview-live-stage").is_some());
        assert!(rt_live.presented("overview-recent-tools").is_some());
        assert!(rt_live.presented("overview-completed-hero").is_none());
    }
}
