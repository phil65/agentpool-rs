//! Headless GPUI UI integration tests for `ChatAI`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_channel::unbounded;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Bounds, TestAppContext, WindowBounds, WindowOptions, px, size};

use super::ChatAI;
use crate::services::agent::{
    AcpLaunchConfig, AgentEvent, AgentLaunchTarget, AgentProfile, AgentProfileStore, AgentRequest,
    ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi, CostInfo, FieldPatch, PlanContentUi,
    PlanItemStatus, PlanItemUi, PlanSnapshot, PromptCapabilitiesInfo, SessionCapabilitiesInfo,
    SessionSummary, SlashCommandUi, ToolCallLocationUi,
};
use crate::settings::AppSettingsStore;

fn test_settings(name: &str) -> AppSettingsStore {
    AppSettingsStore::empty(std::env::temp_dir().join(format!(
        "chatai-ui-test-settings-{name}-{}.json",
        std::process::id()
    )))
}

fn test_window_options() -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            gpui_kit::point(px(0.), px(0.)),
            size(px(1080.), px(740.)),
        ))),
        ..Default::default()
    }
}

#[gpui_kit::test]
fn renders_sessions_sidebar_and_dispatches_resume_and_delete(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-sidebar-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("sidebar"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    let cargo_toml = std::env::current_dir().unwrap().join("Cargo.toml");

    // Feed ACP v2 Connected (with Select + Boolean config), SessionsListed, Usage, Plan,
    // Assistant message, cancellable ToolCall with location, and Compaction entry.
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "TestAgent".into(),
                    agent_version: Some("2.0".into()),
                    session_id: "s-active".into(),
                    config_options: vec![
                        ConfigOptionUi {
                            id: "model".into(),
                            name: "Model".into(),
                            description: None,
                            kind: ConfigOptionKindUi::Select {
                                current_value: "sonnet".into(),
                                options: vec![],
                            },
                        },
                        ConfigOptionUi {
                            id: "thinking".into(),
                            name: "Thinking".into(),
                            description: Some("Enable extended thinking".into()),
                            kind: ConfigOptionKindUi::Boolean {
                                current_value: false,
                            },
                        },
                    ],
                    available_commands: vec![SlashCommandUi {
                        name: "plan".into(),
                        description: "Draft plan".into(),
                        input_hint: Some("topic".into()),
                        is_skill: false,
                        path: None,
                    }],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo {
                        can_delete_session: true,
                        can_additional_directories: true,
                        can_system_prompt: true,
                        prompt: PromptCapabilitiesInfo {
                            embedded_context: true,
                            image: true,
                            audio: false,
                            skill: false,
                        },
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SessionsListed {
                    sessions: vec![
                        SessionSummary {
                            session_id: "s-active".into(),
                            cwd: PathBuf::from("/workspace"),
                            additional_directories: Vec::new(),
                            title: Some("Current Session".into()),
                            updated_at: None,
                            archived: false,
                        },
                        SessionSummary {
                            session_id: "s-older".into(),
                            cwd: PathBuf::from("/workspace"),
                            additional_directories: Vec::new(),
                            title: Some("Older Session".into()),
                            updated_at: None,
                            archived: false,
                        },
                    ],
                    next_cursor: None,
                    append: false,
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::UsageUpdated {
                    used: 5_000,
                    size: 100_000,
                    cost: FieldPatch::Set(CostInfo {
                        amount: 0.01,
                        currency: "USD".into(),
                    }),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::PlanUpdated(PlanSnapshot {
                    plan_id: "p1".into(),
                    content: PlanContentUi::Items(vec![PlanItemUi {
                        content: "Write tests".into(),
                        priority: "high".into(),
                        status: PlanItemStatus::InProgress,
                    }]),
                }),
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::AgentMessageChunk {
                    message_id: "m1".into(),
                    text: "Hello from headless UI test!".into(),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::ToolCallUpdate {
                    id: "tc-1".into(),
                    title: FieldPatch::Set("Inspect Cargo.toml".into()),
                    kind: FieldPatch::Set("read".into()),
                    status: FieldPatch::Set("running".into()),
                    blocks: FieldPatch::Unchanged,
                    locations: FieldPatch::Set(vec![ToolCallLocationUi {
                        path: cargo_toml.clone(),
                        line: Some(1),
                    }]),
                    raw_input: FieldPatch::Set("{\"path\":\"Cargo.toml\"}".into()),
                    raw_output: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(true),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::CompactionUpdate {
                    id: "cmp-1".into(),
                    status: FieldPatch::Set("completed".into()),
                    summary: FieldPatch::Set("Compacted earlier messages.".into()),
                    error: FieldPatch::Unchanged,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Verify key UI elements rendered without duplicate a11y IDs
        assert!(window.find("sidebar-new-session").visible());
        assert!(window.find("slash-cmd-0").visible());
        assert!(window.find("plan-toggle").visible());
        assert!(window.find("cfg-bool-1").visible());
        assert!(window.find("tool-cancel-1").visible());
        assert!(window.find("tool-1-loc-0").visible());
        assert!(window.find("compaction-toggle-2").visible());
        // Delete now lives inside the `...` session options popup menu rather than inline
        assert!(window.find("session-menu-1").visible());
        assert!(window.try_find("session-delete-1").is_none());

        // Click boolean switch -> SetConfigOption(Boolean(true))
        window.click("cfg-bool-1", cx);
        // Click per-tool cancel -> CancelToolCall("tc-1")
        window.click("tool-cancel-1", cx);
        // Invoke delete_session action (triggered from the `...` popup menu)
        chat.update(cx, |this, cx| {
            this.delete_session("s-older".into(), cx);
        });
        // Click tool location chip -> opens read-only syntax-highlighted Editor sheet
        window.click("tool-1-loc-0", cx);
        window.render_frame(cx);
        assert!(window.find("file-viewer-copy-path").visible());

        // Close sheet with Escape, then click toggle-sidebar -> hides sidebar
        window.press("escape", cx);
        window.render_frame(cx);
        window.click("toggle-sidebar", cx);
        window.render_frame(cx);
        assert!(window.try_find("sidebar-new-session").is_none());
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::SetConfigOption {
            config_id,
            value: ConfigOptionValueUi::Boolean(true),
            ..
        } if config_id == "thinking"
    ));
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::CancelToolCall { tool_call_id, .. } if tool_call_id == "tc-1"
    ));
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::DeleteSession { session_id } if session_id == "s-older"
    ));
}

#[gpui_kit::test]
fn manages_agent_profiles_and_connects_with_args_and_env(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let dir = std::env::temp_dir().join(format!("chatai-ui-test-agents-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg_path = dir.join("agents.json");

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(cfg_path.clone()),
                    test_settings("agents"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        // Persist a profile via ChatAI -> writes agents.json and populates selector
        let mut env = BTreeMap::new();
        env.insert("RUST_LOG".to_string(), "debug".to_string());
        chat.update(cx, |this, cx| {
            this.upsert_agent_profile(
                AgentProfile::custom(
                    "agentpool",
                    "AgentPool",
                    "uvx",
                    vec!["agentpool".into(), "serve-acp".into()],
                    env,
                ),
                window,
                cx,
            )
            .expect("save profile");
        });
        window.render_frame(cx);

        // Verify connect bar shows profile connect button & Agents manager button
        assert!(window.find("connect-profile").visible());
        assert!(window.find("open-agents-manager").visible());

        // Open Manage Agents sheet and click Connect on row 0
        window.click("open-agents-manager", cx);
        window.render_frame(cx);
        assert!(window.find("agent-form-save").visible());
        assert!(window.find("agent-profile-connect-0").visible());
        window.click("agent-profile-connect-0", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // Verify persisted JSON file on disk
    let reloaded = AgentProfileStore::load_from(cfg_path);
    assert_eq!(reloaded.profiles().len(), 1);
    assert_eq!(reloaded.profiles()[0].name, "AgentPool");

    // Verify exact Connect request with command, args, and env
    let req = req_rx.try_recv().expect("expected Connect request");
    match req {
        AgentRequest::Connect {
            target:
                AgentLaunchTarget::Profile {
                    name,
                    command,
                    args,
                    env,
                },
            cwd,
            ..
        } => {
            assert_eq!(name, "AgentPool");
            assert_eq!(command, PathBuf::from("uvx"));
            assert_eq!(args, vec!["agentpool", "serve-acp"]);
            assert_eq!(env.get("RUST_LOG").map(String::as_str), Some("debug"));
            assert_eq!(cwd, PathBuf::from("/workspace"));
        }
        other => panic!("unexpected request: {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn slash_autocomplete_inline_image_and_session_setup_sheet(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg =
        std::env::temp_dir().join(format!("chatai-ui-test-m3-{}.json", std::process::id()));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("sidebar"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    // 1x1 transparent PNG
    const ONE_BY_ONE_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "TestAgent".into(),
                    agent_version: None,
                    session_id: "s-m3".into(),
                    config_options: vec![],
                    available_commands: vec![
                        SlashCommandUi {
                            name: "review".into(),
                            description: "Review active diff".into(),
                            input_hint: Some("branch".into()),
                            is_skill: false,
                            path: None,
                        },
                        SlashCommandUi {
                            name: "plan".into(),
                            description: "Draft plan".into(),
                            input_hint: None,
                            is_skill: false,
                            path: None,
                        },
                    ],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo {
                        can_delete_session: false,
                        can_additional_directories: true,
                        can_system_prompt: true,
                        prompt: PromptCapabilitiesInfo {
                            embedded_context: true,
                            image: true,
                            audio: false,
                            skill: false,
                        },
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::AgentImageChunk {
                    message_id: "m-img".into(),
                    mime_type: "image/png".into(),
                    data_base64: ONE_BY_ONE_PNG_B64.into(),
                },
                window,
                cx,
            );
            this.active_session().text_input.update(cx, |input, cx| {
                input.set_value("/rev", window, cx);
            });
        });
        window.render_frame(cx);

        // Slash autocomplete popup shows matching `/review` command
        assert!(window.find(("slash-ac-row", 0usize)).visible());

        // Clicking the autocomplete row inserts `/review ` and dismisses the popup
        window.click(("slash-ac-row", 0usize), cx);
        window.render_frame(cx);
        assert!(window.try_find(("slash-ac-row", 0usize)).is_none());
        let composer_val = chat
            .read(cx)
            .active_session()
            .text_input
            .read(cx)
            .text()
            .to_string();
        assert_eq!(composer_val, "/review ");

        // Open Session Setup sheet and click Save & Start New Session
        window.click("open-session-setup", cx);
        window.render_frame(cx);
        assert!(window.find("setup-save-new-session").visible());
        window.click("setup-save-new-session", cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::NewSession { .. }
    ));
}

#[gpui_kit::test]
fn browses_acp_registry_adds_profile_and_connects(cx: &mut TestAppContext) {
    use crate::services::agent::{
        AgentSource, PackageDistribution, RegistryAgent, RegistryDistribution, RegistryIndex,
    };

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let dir = std::env::temp_dir().join(format!("chatai-ui-test-registry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg_path = dir.join("agents.json");

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(cfg_path.clone()),
                    test_settings("agents"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    let mock_registry = RegistryIndex {
        version: "1.0.0".into(),
        agents: vec![
            RegistryAgent {
                id: "amp-acp".into(),
                name: "Amp".into(),
                version: "0.13.0".into(),
                description: "Amp coding agent".into(),
                repository: Some("https://github.com/sourcegraph/amp-acp".into()),
                website: Some("https://ampcode.com".into()),
                authors: vec!["Sourcegraph".into()],
                license: Some("Apache-2.0".into()),
                license_url: None,
                icon: None,
                distribution: RegistryDistribution {
                    binary: BTreeMap::new(),
                    npx: Some(PackageDistribution {
                        package: "@sourcegraph/amp-acp".into(),
                        args: vec![],
                        env: BTreeMap::new(),
                    }),
                    uvx: None,
                },
            },
            RegistryAgent {
                id: "agentpool".into(),
                name: "AgentPool".into(),
                version: "0.5.0".into(),
                description: "Multi-agent ACP hub".into(),
                repository: None,
                website: None,
                authors: vec![],
                license: Some("MIT".into()),
                license_url: None,
                icon: None,
                distribution: RegistryDistribution {
                    binary: BTreeMap::new(),
                    npx: None,
                    uvx: Some(PackageDistribution {
                        package: "agentpool".into(),
                        args: vec!["serve-acp".into()],
                        env: BTreeMap::new(),
                    }),
                },
            },
        ],
    };

    cx.update_window(window_handle, |_, window, cx| {
        // Seed preloaded registry index so no network requests happen in tests
        chat.update(cx, |this, cx| {
            this.registry_cache = Some(mock_registry);
            cx.notify();
        });
        window.render_frame(cx);

        // Open Manage Agents sheet and switch to ACP Registry tab
        window.click("open-agents-manager", cx);
        window.render_frame(cx);
        assert!(window.find("agents-tab-registry").visible());
        window.click("agents-tab-registry", cx);
        window.render_frame(cx);

        // Both registry agents are listed
        assert!(window.find("registry-agent-add-0").visible());
        assert!(window.find("registry-agent-add-1").visible());

        // Add AgentPool (row 1) -> persists to agents.json and removes its "Add" button
        window.click("registry-agent-add-1", cx);
        window.render_frame(cx);
        assert!(window.try_find("registry-agent-add-1").is_none());
        assert!(window.find("registry-agent-connect-1").visible());

        // Connect to AgentPool -> emits AgentRequest::Connect(Registry) and closes sheet
        window.click("registry-agent-connect-1", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // Verify persisted Registry profile on disk
    let reloaded = AgentProfileStore::load_from(cfg_path);
    assert_eq!(reloaded.profiles().len(), 1);
    assert_eq!(reloaded.profiles()[0].name, "AgentPool");
    assert!(matches!(
        &reloaded.profiles()[0].source,
        AgentSource::Registry { registry_id, .. } if registry_id == "agentpool"
    ));

    // Verify emitted Connect request targets Registry
    let req = req_rx.try_recv().expect("expected Connect request");
    match req {
        AgentRequest::Connect {
            target:
                AgentLaunchTarget::Registry {
                    name, registry_id, ..
                },
            cwd,
            ..
        } => {
            assert_eq!(name, "AgentPool");
            assert_eq!(registry_id, "agentpool");
            assert_eq!(cwd, PathBuf::from("/workspace"));
        }
        other => panic!("unexpected request: {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn unstable_extensions_command_palette_and_persistent_settings(cx: &mut TestAppContext) {
    use crate::settings::ThemePreference;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let dir = std::env::temp_dir().join(format!("chatai-ui-test-ext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let agents_path = dir.join("agents.json");
    let settings_path = dir.join("settings.json");

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(agents_path.clone()),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            // Save a profile with a default boolean config option
            let mut profile =
                AgentProfile::custom("demo", "Demo Agent", "demo-acp", vec![], BTreeMap::new());
            profile
                .default_config_options
                .insert("thinking".into(), serde_json::Value::Bool(true));
            this.upsert_agent_profile(profile, window, cx).unwrap();
            this.active_connection_mut().active_profile_id = Some("demo".into());

            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "Demo Agent".into(),
                    agent_version: None,
                    session_id: "s-1".into(),
                    config_options: vec![ConfigOptionUi {
                        id: "thinking".into(),
                        name: "Thinking".into(),
                        description: None,
                        kind: ConfigOptionKindUi::Boolean {
                            current_value: false,
                        },
                    }],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo {
                        can_delete_session: false,
                        can_additional_directories: true,
                        can_system_prompt: true,
                        can_fork_session: true,
                        can_set_title: true,
                        can_archive_session: true,
                        can_mcp_stdio: true,
                        can_mcp_http: true,
                        can_mcp_acp: true,
                        prompt: PromptCapabilitiesInfo::default(),
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SessionsListed {
                    sessions: vec![
                        SessionSummary {
                            session_id: "s-1".into(),
                            cwd: PathBuf::from("/workspace"),
                            additional_directories: Vec::new(),
                            title: Some("First Session".into()),
                            updated_at: None,
                            archived: false,
                        },
                        SessionSummary {
                            session_id: "s-2".into(),
                            cwd: PathBuf::from("/workspace"),
                            additional_directories: Vec::new(),
                            title: Some("Second Session".into()),
                            updated_at: None,
                            archived: false,
                        },
                    ],
                    next_cursor: None,
                    append: false,
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::CursorUpdated {
                    session_id: "s-1".into(),
                    cursor: Some("cur-42".into()),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::PromptSuggestionsUpdated(vec![
                    "Explain the architecture".into(),
                    "Write unit tests".into(),
                ]),
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // 1. Prompt suggestions, direct archive button, and `...` extended options popup are visible
        //    while Fork / Rename are tucked inside the popup menu rather than cluttering each row.
        assert!(window.find("prompt-suggestion-0").visible());
        assert!(window.find("session-archive-1").visible());
        assert!(window.find("session-menu-0").visible());
        assert!(window.try_find("session-fork-0").is_none());
        assert!(window.try_find("session-rename-0").is_none());
        assert!(window.find("sidebar-toggle-archived").visible());

        // 2. Fork active session (via menu action) -> passes cursor_id "cur-42"
        chat.update(cx, |this, cx| {
            this.fork_session("s-1".into(), cx);
        });
        // 3. Click direct Archive button on second session -> ArchiveSession("s-2")
        window.click("session-archive-1", cx);
        // 4. Click prompt suggestion chip -> dispatches Prompt
        window.click("prompt-suggestion-0", cx);
        window.render_frame(cx);

        // 5. Open Command Palette via button and verify it renders
        window.click("open-command-palette", cx);
        window.render_frame(cx);
        assert!(window.find("command-palette").visible());
        window.press("escape", cx);
        window.render_frame(cx);

        // 6. Open Settings sheet, select Dark theme, and save -> persists settings.json
        window.click("open-settings", cx);
        window.render_frame(cx);
        assert!(window.find("settings-theme-dark").visible());
        assert!(window.find("settings-save-agent-defaults").visible());
        window.click("settings-theme-dark", cx);
        window.click("settings-save-btn", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // Drain expected outgoing requests:
    // (1) Profile default auto-applied on Connected
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::SetConfigOption {
            config_id,
            value: ConfigOptionValueUi::Boolean(true),
            ..
        } if config_id == "thinking"
    ));
    // (2) ForkSession with cursor_id
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::ForkSession {
            session_id,
            cursor_id,
            ..
        } if session_id == "s-1" && cursor_id.as_deref() == Some("cur-42")
    ));
    // (3) ArchiveSession
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::ArchiveSession { session_id } if session_id == "s-2"
    ));
    // (4) Prompt dispatched from prompt suggestion chip
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::Prompt { content, .. } if content == "Explain the architecture"
    ));

    // Flush off-thread settings persistence and verify settings.json on disk
    cx.run_until_parked();
    let reloaded_settings = AppSettingsStore::load_from(settings_path);
    assert_eq!(reloaded_settings.settings().theme, ThemePreference::Dark);

    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn renders_live_agent_terminal_and_dispatches_cancel(cx: &mut TestAppContext) {
    use crate::services::agent::{TerminalExitInfo, ToolCallBlock};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg =
        std::env::temp_dir().join(format!("chatai-ui-test-term-{}.json", std::process::id()));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("term"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "TermAgent".into(),
                    agent_version: None,
                    session_id: "s-term".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::ToolCallUpdate {
                    id: "tc-run".into(),
                    title: FieldPatch::Set("Run build".into()),
                    kind: FieldPatch::Set("execute".into()),
                    status: FieldPatch::Set("running".into()),
                    blocks: FieldPatch::Set(vec![ToolCallBlock::Terminal {
                        terminal_id: "term-99".into(),
                    }]),
                    locations: FieldPatch::Unchanged,
                    raw_input: FieldPatch::Unchanged,
                    raw_output: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(false),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::TerminalUpdated {
                    terminal_id: "term-99".into(),
                    command: FieldPatch::Set("cargo test --all".into()),
                    cwd: FieldPatch::Set(PathBuf::from("/workspace")),
                    output: FieldPatch::Unchanged,
                    exit_status: FieldPatch::Unchanged,
                    size: FieldPatch::Set((100, 24)),
                    cancellable: FieldPatch::Set(true),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::TerminalOutputChunk {
                    terminal_id: "term-99".into(),
                    bytes: b"\x1b[1;32mCompiling chatai\x1b[0m\n".to_vec(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Live terminal card auto-expands with Copy & Cancel buttons visible
        assert!(window.find("tool-0-term-0-copy").visible());
        assert!(window.find("tool-0-term-0-cancel").visible());

        // Clicking Cancel dispatches AgentRequest::CancelTerminal("term-99")
        window.click("tool-0-term-0-cancel", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // Once exited, Cancel button disappears. This is a content-only change: it must not
    // notify `ChatAI` (which would redraw every dock panel), yet the session pane that
    // displays the thread must be notified, since in the app that is what invalidates its
    // cached dock view (`render_frame` refreshes and bypasses those caches, so the pane's
    // notification is asserted directly). Observers run once the update's effects flush,
    // so they live outside the update and are checked after it.
    cx.run_until_parked(); // settle earlier work (e.g. the workspace file scan) first
    let chat_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let pane_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let (_chat_observer, _pane_observer) = cx.update(|cx| {
        let counter = chat_notifies.clone();
        let chat_observer = cx.observe(&chat, move |_, _| counter.set(counter.get() + 1));
        let pane_counter = pane_notifies.clone();
        let primary_panel = chat.read(cx).primary_panel.upgrade().expect("primary pane");
        let pane_observer = cx.observe(&primary_panel, move |_, _| {
            pane_counter.set(pane_counter.get() + 1)
        });
        (chat_observer, pane_observer)
    });
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::TerminalUpdated {
                    terminal_id: "term-99".into(),
                    command: FieldPatch::Unchanged,
                    cwd: FieldPatch::Unchanged,
                    output: FieldPatch::Unchanged,
                    exit_status: FieldPatch::Set(TerminalExitInfo {
                        exit_code: Some(0),
                        signal: None,
                    }),
                    size: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(false),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        chat_notifies.get(),
        0,
        "content-only streaming must not notify the whole workspace"
    );
    assert!(
        pane_notifies.get() > 0,
        "the session pane displaying the thread must be notified to redraw"
    );
    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("tool-0-term-0-cancel").is_none());
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::CancelTerminal { terminal_id, .. } if terminal_id == "term-99"
    ));
}

#[gpui_kit::test]
fn attaches_agent_skills_and_dispatches_skill_references(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg =
        std::env::temp_dir().join(format!("chatai-ui-test-skills-{}.json", std::process::id()));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("skills"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "SkillAgent".into(),
                    agent_version: Some("2.0".into()),
                    session_id: "s-skills".into(),
                    config_options: vec![],
                    available_commands: vec![
                        SlashCommandUi {
                            name: "pdf-processing".into(),
                            description: "Extract text and tables from PDFs".into(),
                            input_hint: None,
                            is_skill: true,
                            path: Some(PathBuf::from("/skills/pdf-processing/SKILL.md")),
                        },
                        SlashCommandUi {
                            name: "code-review".into(),
                            description: "Audit pull requests".into(),
                            input_hint: None,
                            is_skill: true,
                            path: None,
                        },
                    ],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo {
                        can_mcp_acp: true,
                        prompt: PromptCapabilitiesInfo {
                            skill: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Clicking a skill chip in the composer strip attaches it as a Skill chip
        assert!(window.find("slash-cmd-0").visible());
        window.click("slash-cmd-0", cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find((gpui_kit::ElementId::from("composer-skill-0"), "remove"))
                .is_some()
        );
        assert_eq!(
            chat.read(cx).active_session().selected_skills,
            vec!["pdf-processing"]
        );

        // Typing `/code` opens autocomplete, and clicking attaches the second skill
        chat.update(cx, |this, cx| {
            this.active_session().text_input.update(cx, |input, cx| {
                input.set_value("/code", window, cx);
            });
        });
        window.render_frame(cx);
        assert!(window.find(("slash-ac-row", 0usize)).visible());
        window.click(("slash-ac-row", 0usize), cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find((gpui_kit::ElementId::from("composer-skill-1"), "remove"))
                .is_some()
        );
        assert_eq!(
            chat.read(cx).active_session().selected_skills,
            vec!["pdf-processing", "code-review"]
        );

        // Enter prompt text and click send -> emits Prompt with both skills
        chat.update(cx, |this, cx| {
            this.active_session().text_input.update(cx, |input, cx| {
                input.set_value("Inspect report.pdf", window, cx);
            });
        });
        window.render_frame(cx);
        window.click("send", cx);
        window.render_frame(cx);

        // Skill chips are cleared after submission
        assert!(
            window
                .try_find((gpui_kit::ElementId::from("composer-skill-0"), "remove"))
                .is_none()
        );
        assert!(chat.read(cx).active_session().selected_skills.is_empty());

        // Open Context sheet and verify ACP tunnel MCP mode is present
        window.click("open-session-setup", cx);
        window.render_frame(cx);
        assert!(window.find("setup-mcp-mode-acp").visible());
    })
    .unwrap();

    match req_rx.try_recv().expect("expected Prompt request") {
        AgentRequest::Prompt {
            content,
            files,
            skills,
            ..
        } => {
            assert_eq!(content, "Inspect report.pdf");
            assert!(files.is_empty());
            assert_eq!(skills, vec!["pdf-processing", "code-review"]);
        }
        other => panic!("unexpected request: {other:?}"),
    }
}

#[gpui_kit::test]
fn renders_expandable_subagent_tree_inspects_child_and_cancels(cx: &mut TestAppContext) {
    use crate::services::agent::{SessionActivity, ToolCallBlock};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-subagents-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("subagents"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "ParentAgent".into(),
                    agent_version: Some("2.0".into()),
                    session_id: "s-parent".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SessionsListed {
                    sessions: vec![SessionSummary {
                        session_id: "s-parent".into(),
                        cwd: PathBuf::from("/workspace"),
                        additional_directories: Vec::new(),
                        title: Some("Main Workspace Task".into()),
                        updated_at: None,
                        archived: false,
                    }],
                    next_cursor: None,
                    append: false,
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::ToolCallUpdate {
                    id: "tc-sub".into(),
                    title: FieldPatch::Set("Delegate research".into()),
                    kind: FieldPatch::Set("other".into()),
                    status: FieldPatch::Set("running".into()),
                    blocks: FieldPatch::Set(vec![ToolCallBlock::SubagentSession {
                        session_id: "s-sub-1".into(),
                    }]),
                    locations: FieldPatch::Unchanged,
                    raw_input: FieldPatch::Unchanged,
                    raw_output: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(false),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SubagentUpdated {
                    parent_session_id: "s-parent".into(),
                    session_id: "s-sub-1".into(),
                    title: FieldPatch::Set("Codebase Researcher".into()),
                    description: FieldPatch::Set("Audit ACP protocol handlers".into()),
                    state: FieldPatch::Set(SessionActivity::Running),
                    cwd: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(true),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SubagentEvent {
                    session_id: "s-sub-1".into(),
                    event: Box::new(AgentEvent::SubagentUpdated {
                        parent_session_id: "s-sub-1".into(),
                        session_id: "s-sub-1a".into(),
                        title: FieldPatch::Set("Leaf Worker".into()),
                        description: FieldPatch::Unchanged,
                        state: FieldPatch::Set(SessionActivity::Idle {
                            stop_reason: Some("EndTurn".into()),
                        }),
                        cwd: FieldPatch::Unchanged,
                        cancellable: FieldPatch::Set(false),
                    }),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SubagentEvent {
                    session_id: "s-sub-1".into(),
                    event: Box::new(AgentEvent::AgentMessageChunk {
                        message_id: "sub-m-1".into(),
                        text: "Found all handlers cleanly.".into(),
                    }),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // 1. Sidebar tree shows expand/collapse chevron, child row, grandchild row, and cancel button
        assert!(window.find("session-tree-toggle-0").visible());
        assert!(window.find(("subagent-select", 0usize)).visible());
        assert!(window.find(("subagent-select", 1usize)).visible());
        assert!(window.find("subagent-cancel-0").visible());
        // Parent transcript auto-expands tool call with inline Subagent Inspect button
        assert!(window.find("tool-0-sub-0-inspect").visible());

        // 2. Collapse & re-expand the sidebar subagent tree
        window.click("session-tree-toggle-0", cx);
        window.render_frame(cx);
        assert!(window.try_find(("subagent-select", 0usize)).is_none());
        window.click("session-tree-toggle-0", cx);
        window.render_frame(cx);
        assert!(window.find(("subagent-select", 0usize)).visible());

        // 3. Click Inspect on the inline subagent card -> switches viewport to read-only child view
        window.click("tool-0-sub-0-inspect", cx);
        window.render_frame(cx);
        assert!(window.find("subagent-back-to-parent").visible());
        assert!(window.find("subagent-return-parent").visible());
        assert!(window.find("subagent-view-cancel").visible());
        assert!(window.try_find("send").is_none());

        // 4. Cancel subagent from the breadcrumb header -> dispatches CancelSubagent("s-sub-1")
        window.click("subagent-view-cancel", cx);
        window.render_frame(cx);

        // 5. Click Back -> returns to root session and restores composer
        window.click("subagent-back-to-parent", cx);
        window.render_frame(cx);
        assert!(window.try_find("subagent-back-to-parent").is_none());
        assert!(window.find("send").visible());
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().expect("expected CancelSubagent request"),
        AgentRequest::CancelSubagent { session_id } if session_id == "s-sub-1"
    ));
}

#[gpui_kit::test]
fn multi_session_preserves_drafts_tracks_background_unread_and_closes(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-multisession-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("multisession"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        // 1. Open s-1 and s-2 concurrently
        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::Connected {
                        agent_name: "MultiAgent".into(),
                        agent_version: Some("2.0".into()),
                        session_id: "s-1".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo::default(),
                    },
                    AgentEvent::SessionCreated {
                        session_id: "s-2".into(),
                        cwd: None,
                        config_options: vec![],
                        available_commands: vec![],
                        delegation_id: None,
                    },
                    AgentEvent::SessionsListed {
                        sessions: vec![
                            SessionSummary {
                                session_id: "s-1".into(),
                                cwd: PathBuf::from("/workspace"),
                                additional_directories: Vec::new(),
                                title: Some("Session One".into()),
                                updated_at: None,
                                archived: false,
                            },
                            SessionSummary {
                                session_id: "s-2".into(),
                                cwd: PathBuf::from("/workspace"),
                                additional_directories: Vec::new(),
                                title: Some("Session Two".into()),
                                updated_at: None,
                                archived: false,
                            },
                        ],
                        next_cursor: None,
                        append: false,
                    },
                ],
                window,
                cx,
            );
            // Type unsent draft in s-2
            this.active_session().text_input.update(cx, |input, cx| {
                input.set_value("draft for s-2", window, cx);
            });
        });
        window.render_frame(cx);

        // 2. Click s-1 in sidebar -> instant in-memory switch (no ResumeSession request sent)
        window.click(("session-select", 0usize), cx);
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx)
                .active_connection()
                .active_session_id
                .as_deref(),
            Some("s-1")
        );
        assert!(
            req_rx.try_recv().is_err(),
            "already-open session must switch in memory"
        );

        // Type separate unsent draft in s-1
        chat.update(cx, |this, cx| {
            this.active_session().text_input.update(cx, |input, cx| {
                input.set_value("draft for s-1", window, cx);
            });
            // 3. Background output arrives for s-2 while s-1 is focused!
            this.handle_agent_events(
                vec![AgentEvent::SessionEvent {
                    session_id: "s-2".into(),
                    event: Box::new(AgentEvent::AgentMessageChunk {
                        message_id: "m-bg".into(),
                        text: "Background reply in session two!".into(),
                    }),
                }],
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Unread badge appears on s-2 (row 1), while s-1 remains clean
        assert!(window.find(("session-unread", 1usize)).visible());
        assert_eq!(
            chat.read(cx)
                .active_thread_entity()
                .read(cx)
                .entries()
                .len(),
            0
        );

        // 4. Switch back to s-2 -> clears unread badge, preserves draft, shows background reply
        window.click(("session-select", 1usize), cx);
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx)
                .active_connection()
                .active_session_id
                .as_deref(),
            Some("s-2")
        );
        assert!(window.try_find(("session-unread", 1usize)).is_none());
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "draft for s-2"
        );
        assert_eq!(
            chat.read(cx)
                .active_thread_entity()
                .read(cx)
                .entries()
                .len(),
            1
        );

        // Switch back to s-1 -> s-1's draft is still preserved
        window.click(("session-select", 0usize), cx);
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "draft for s-1"
        );

        // 5. Close s-2 -> emits CloseSession and removes s-2 from open_sessions on SessionClosed
        chat.update(cx, |this, cx| {
            this.close_session("s-2".into(), cx);
            this.handle_agent_event(
                AgentEvent::SessionClosed {
                    session_id: "s-2".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(chat.read(cx).active_connection().open_sessions.len(), 1);
        assert!(chat.read(cx).open_session("s-1").is_some());
        assert!(chat.read(cx).open_session("s-2").is_none());
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().expect("expected CloseSession request"),
        AgentRequest::CloseSession { session_id } if session_id == "s-2"
    ));
}

#[gpui_kit::test]
fn keymap_actions_drive_workspace_and_persist_mcp_presets(cx: &mut TestAppContext) {
    use crate::services::agent::McpServerConfig;
    use crate::settings::McpServerPreset;
    use gpui_kit::Focusable as _;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-keymap-agents-{}.json",
        std::process::id()
    ));
    let settings_path = std::env::temp_dir().join(format!(
        "chatai-ui-test-keymap-settings-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&settings_path);

    let mut initial_settings = AppSettingsStore::empty(settings_path.clone());
    initial_settings.settings_mut().mcp_server_presets = vec![
        McpServerPreset::enabled(McpServerConfig::Stdio {
            name: "fs".into(),
            command: PathBuf::from("npx"),
            args: vec!["-y".into(), "mcp-fs".into()],
            env: BTreeMap::new(),
        }),
        McpServerPreset {
            enabled: false,
            server: McpServerConfig::Http {
                name: "docs".into(),
                url: "https://mcp.example.com".into(),
                headers: BTreeMap::new(),
            },
        },
    ];

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    initial_settings,
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    #[cfg(target_os = "macos")]
    let (chord_sidebar, chord_new, chord_close, chord_palette) =
        ("cmd-b", "cmd-n", "cmd-w", "cmd-k");
    #[cfg(not(target_os = "macos"))]
    let (chord_sidebar, chord_new, chord_close, chord_palette) =
        ("ctrl-b", "ctrl-n", "ctrl-w", "ctrl-k");

    cx.update_window(window_handle, |_, window, cx| {
        // Startup setup should only activate enabled MCP presets
        assert_eq!(chat.read(cx).session_setup.mcp_servers.len(), 1);
        assert_eq!(chat.read(cx).session_setup.mcp_servers[0].name(), "fs");

        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "KeymapAgent".into(),
                    agent_version: None,
                    session_id: "s-1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo {
                        can_mcp_stdio: true,
                        can_mcp_http: true,
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SessionCreated {
                    session_id: "s-2".into(),
                    cwd: None,
                    config_options: vec![],
                    available_commands: vec![],
                    delegation_id: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Focus workspace root and exercise typed keymap actions
        let handle = chat.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        window.render_frame(cx);

        // 1. Toggle sidebar via keybinding
        assert!(chat.read(cx).sidebar_open);
        window.press(chord_sidebar, cx);
        window.render_frame(cx);
        assert!(!chat.read(cx).sidebar_open);

        // 2. Start new session via keybinding -> carries enabled MCP preset
        window.press(chord_new, cx);
        window.render_frame(cx);

        // 3. Close active session (s-2) via keybinding when >1 sessions are open
        window.press(chord_close, cx);
        window.render_frame(cx);

        // 4. Open Command Palette via keybinding (displays Kbd badges)
        window.press(chord_palette, cx);
        window.render_frame(cx);
        assert!(window.find("command-palette").visible());
        window.press("escape", cx);
        window.render_frame(cx);

        // 5. Open Session Setup sheet, toggle presets (disable "fs", enable "docs"), and Save
        chat.update(cx, |this, cx| this.open_session_setup_sheet(window, cx));
        window.render_frame(cx);
        window.click("setup-mcp-toggle-0", cx);
        window.click("setup-mcp-toggle-1", cx);
        window.render_frame(cx);
        window.click("setup-save", cx);
        window.render_frame(cx);

        assert_eq!(chat.read(cx).session_setup.mcp_servers.len(), 1);
        assert_eq!(chat.read(cx).session_setup.mcp_servers[0].name(), "docs");
    })
    .unwrap();

    // Verify outgoing requests from keyboard shortcuts
    assert!(matches!(
        req_rx.try_recv().expect("expected NewSession from shortcut"),
        AgentRequest::NewSession { setup, .. }
            if setup.mcp_servers.len() == 1 && setup.mcp_servers[0].name() == "fs"
    ));
    assert!(matches!(
        req_rx.try_recv().expect("expected CloseSession from shortcut"),
        AgentRequest::CloseSession { session_id } if session_id == "s-2"
    ));

    // Flush off-thread settings persistence and verify presets on disk
    cx.run_until_parked();
    let reloaded = AppSettingsStore::load_from(settings_path.clone());
    assert_eq!(reloaded.settings().mcp_server_presets.len(), 2);
    assert!(!reloaded.settings().mcp_server_presets[0].enabled);
    assert!(reloaded.settings().mcp_server_presets[1].enabled);
    let enabled = reloaded.settings().enabled_mcp_servers();
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled[0].name(), "docs");

    let _ = std::fs::remove_file(&settings_path);
}

#[gpui_kit::test]
fn multi_connection_workspace_isolates_agents_routes_background_events_and_closes(
    cx: &mut TestAppContext,
) {
    use gpui_kit::Focusable as _;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx_1, req_rx_1) = unbounded::<AgentRequest>();
    let (_ev_tx_1, ev_rx_1) = unbounded::<AgentEvent>();
    let (req_tx_2, req_rx_2) = unbounded::<AgentRequest>();
    let (_ev_tx_2, ev_rx_2) = unbounded::<AgentEvent>();

    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-multiconn-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/repo-alpha"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("multiconn"),
                    req_tx_1.clone(),
                    ev_rx_1,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        let conn1_id = chat.read(cx).active_connection_id;

        // 1. Connect Connection 1 (Claude Code on /repo-alpha) and draft a message
        chat.update(cx, |this, cx| {
            this.handle_agent_event_for(
                conn1_id,
                AgentEvent::Connected {
                    agent_name: "Claude Code".into(),
                    agent_version: Some("1.0".into()),
                    session_id: "alpha-1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.active_session()
                .text_input
                .update(cx, |input, cx| input.set_value("alpha draft", window, cx));
        });

        // 2. Add Connection 2 (AgentPool on /repo-beta) -> automatically switches focus to it
        let conn2_id = chat.update(cx, |this, cx| {
            let id = this.add_connection_with_channels(
                PathBuf::from("/repo-beta"),
                req_tx_2.clone(),
                ev_rx_2,
                window,
                cx,
            );
            this.handle_agent_event_for(
                id,
                AgentEvent::Connected {
                    agent_name: "AgentPool".into(),
                    agent_version: Some("2.0".into()),
                    session_id: "beta-1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.active_session()
                .text_input
                .update(cx, |input, cx| input.set_value("beta draft", window, cx));
            id
        });
        window.render_frame(cx);

        assert_eq!(chat.read(cx).connections.len(), 2);
        assert_eq!(chat.read(cx).active_connection_id, conn2_id);
        assert_eq!(
            chat.read(cx).active_connection().cwd,
            PathBuf::from("/repo-beta")
        );

        // 3. Stream an assistant reply on background Connection 1 while Connection 2 is active
        chat.update(cx, |this, cx| {
            this.handle_agent_event_for(
                conn1_id,
                AgentEvent::SessionEvent {
                    session_id: "alpha-1".into(),
                    event: Box::new(AgentEvent::AgentMessageChunk {
                        message_id: "m-alpha-1".into(),
                        text: "Background response from Claude Code!".into(),
                    }),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Connection 2's transcript stays clean; Connection 1 shows unread badge in Agents strip
        assert_eq!(
            chat.read(cx)
                .active_thread_entity()
                .read(cx)
                .entries()
                .len(),
            0
        );
        assert!(window.find(("connection-unread", 0usize)).visible());

        // 4. Switch to Connection 1 via sidebar -> clears unread, shows reply + preserved draft
        window.click(("connection-select", 0usize), cx);
        window.render_frame(cx);
        assert_eq!(chat.read(cx).active_connection_id, conn1_id);
        assert!(window.try_find(("connection-unread", 0usize)).is_none());
        assert_eq!(
            chat.read(cx)
                .active_thread_entity()
                .read(cx)
                .entries()
                .len(),
            1
        );
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "alpha draft"
        );

        // 5. Cycle back to Connection 2 via Ctrl+Tab (NextConnection action)
        let handle = chat.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        window.render_frame(cx);
        window.press("ctrl-tab", cx);
        window.render_frame(cx);
        assert_eq!(chat.read(cx).active_connection_id, conn2_id);
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "beta draft"
        );

        // 6. Close Connection 2 via sidebar close button -> sends Disconnect to conn2 only
        window.click("connection-close-1", cx);
        window.render_frame(cx);
        assert_eq!(chat.read(cx).connections.len(), 1);
        assert_eq!(chat.read(cx).active_connection_id, conn1_id);
    })
    .unwrap();

    assert!(
        req_rx_1.try_recv().is_err(),
        "conn1 should not be disconnected"
    );
    assert!(matches!(
        req_rx_2
            .try_recv()
            .expect("conn2 should receive Disconnect"),
        AgentRequest::Disconnect
    ));
}

#[gpui_kit::test]
fn pins_and_unpins_sessions_with_persistence_and_sidebar_ordering(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-pin-agents-{}.json",
        std::process::id()
    ));
    let settings_path = std::env::temp_dir().join(format!(
        "chatai-ui-test-pin-settings-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&settings_path);

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "PinAgent".into(),
                    agent_version: None,
                    session_id: "s-1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SessionsListed {
                    sessions: vec![
                        SessionSummary {
                            session_id: "s-1".into(),
                            cwd: PathBuf::from("/workspace"),
                            additional_directories: Vec::new(),
                            title: Some("First thread".into()),
                            updated_at: None,
                            archived: false,
                        },
                        SessionSummary {
                            session_id: "s-2".into(),
                            cwd: PathBuf::from("/workspace"),
                            additional_directories: Vec::new(),
                            title: Some("Second thread".into()),
                            updated_at: None,
                            archived: false,
                        },
                    ],
                    next_cursor: None,
                    append: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Initially nothing pinned -> no Pinned heading or pin indicator
        assert!(window.try_find("sidebar-pinned-heading").is_none());
        assert!(window.try_find(("session-pin-indicator", 0usize)).is_none());

        // Pin the second session ("s-2") -> moves to index 0 under Pinned heading
        chat.update(cx, |this, cx| this.toggle_pin_session("s-2".into(), cx));
        window.render_frame(cx);

        assert!(window.find("sidebar-pinned-heading").visible());
        assert!(window.find(("sidebar-dir-toggle", 0usize)).visible());
        assert!(window.find(("session-pin-indicator", 0usize)).visible());
        assert!(window.try_find(("session-pin-indicator", 1usize)).is_none());

        // Switching grouping to Flat shows the Recent heading below Pinned
        window.click("sidebar-toggle-grouping", cx);
        window.render_frame(cx);
        assert!(window.find("sidebar-recent-heading").visible());
        window.click("sidebar-toggle-grouping", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // Flush off-thread settings persistence and verify agent-scoped pin persisted on disk
    cx.run_until_parked();
    let pin_scope = cx
        .update_window(window_handle, |_, _, cx| {
            chat.read(cx).active_connection().pin_scope_key()
        })
        .unwrap();
    let reloaded = AppSettingsStore::load_from(settings_path.clone());
    assert!(reloaded.settings().is_session_pinned_for(&pin_scope, "s-2"));

    cx.update_window(window_handle, |_, window, cx| {
        // Archiving a pinned session auto-unpins it
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::SessionArchived {
                    session_id: "s-2".into(),
                    archived: true,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert!(!chat.read(cx).is_session_pinned("s-2"));
        assert!(window.try_find("sidebar-pinned-heading").is_none());
    })
    .unwrap();

    cx.run_until_parked();
    let reloaded = AppSettingsStore::load_from(settings_path.clone());
    assert!(!reloaded.settings().is_session_pinned_for(&pin_scope, "s-2"));
    assert!(reloaded.settings().pinned_sessions.is_empty());
    let _ = std::fs::remove_file(&settings_path);
}

#[gpui_kit::test]
fn fallback_elicitation_subagent_cancel_plan_and_batch_coalescing(cx: &mut TestAppContext) {
    use crate::services::agent::{
        ElicitationDecision, ElicitationModeUi, PendingElicitation, PlanContentUi, PlanItemStatus,
        PlanItemUi, PlanSnapshot, SessionActivity, ToolCallBlock,
    };

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
    let cwd = std::env::current_dir().unwrap();
    let settings_path = std::env::temp_dir().join(format!(
        "chatai-ui-routing-batch-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&settings_path);
    let profiles_path = std::env::temp_dir().join(format!(
        "chatai-ui-routing-batch-profiles-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&profiles_path);

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: cwd.clone(),
                    },
                    AgentProfileStore::empty(profiles_path.clone()),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        // 1. Pre-session request-scoped elicitation lands on `fallback_session` and resolves cleanly
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::ElicitationRequested(PendingElicitation {
                    request_id: 99,
                    message: "Enter token".into(),
                    mode: ElicitationModeUi::Form {
                        title: Some("Auth Token".into()),
                        description: None,
                        fields: Vec::new(),
                    },
                }),
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx)
                .active_connection()
                .fallback_session
                .thread
                .read(cx)
                .pending_elicitations()
                .len(),
            1
        );

        chat.update(cx, |this, cx| {
            this.respond_elicitation(99, ElicitationDecision::Decline, window, cx);
        });
        window.render_frame(cx);
        assert!(
            chat.read(cx)
                .active_connection()
                .fallback_session
                .thread
                .read(cx)
                .pending_elicitations()
                .is_empty(),
            "fallback_session elicitation must be cleared on respond"
        );

        // 2. Connect + deliver 64 streaming chunks in one coalesced batch
        let mut batch = vec![AgentEvent::Connected {
            agent_name: "BatchAgent".into(),
            agent_version: None,
            session_id: "s-1".into(),
            config_options: Vec::new(),
            available_commands: Vec::new(),
            auth_methods: Vec::new(),
            capabilities: SessionCapabilitiesInfo::default(),
        }];
        for i in 0..64 {
            batch.push(AgentEvent::SessionEvent {
                session_id: "s-1".into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "m-1".into(),
                    text: format!("{i},"),
                }),
            });
        }
        chat.update(cx, |this, cx| {
            this.handle_agent_events(batch, window, cx);
        });
        window.render_frame(cx);

        let entries = chat
            .read(cx)
            .active_thread_entity()
            .read(cx)
            .entries()
            .len();
        assert_eq!(entries, 1);

        // 3. Subagent with its own plan, cancellable tool call & terminal
        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::SessionEvent {
                        session_id: "s-1".into(),
                        event: Box::new(AgentEvent::SubagentUpdated {
                            parent_session_id: "s-1".into(),
                            session_id: "sub-1".into(),
                            title: FieldPatch::Set("Worker".into()),
                            description: FieldPatch::Unchanged,
                            state: FieldPatch::Set(SessionActivity::Running),
                            cwd: FieldPatch::Unchanged,
                            cancellable: FieldPatch::Set(true),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-1".into(),
                        event: Box::new(AgentEvent::SubagentEvent {
                            session_id: "sub-1".into(),
                            event: Box::new(AgentEvent::PlanUpdated(PlanSnapshot {
                                plan_id: "sub-plan".into(),
                                content: PlanContentUi::Items(vec![PlanItemUi {
                                    content: "Subagent step 1".into(),
                                    priority: "high".into(),
                                    status: PlanItemStatus::InProgress,
                                }]),
                            })),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-1".into(),
                        event: Box::new(AgentEvent::SubagentEvent {
                            session_id: "sub-1".into(),
                            event: Box::new(AgentEvent::ToolCallUpdate {
                                id: "tc-sub-1".into(),
                                title: FieldPatch::Set("Sub shell".into()),
                                kind: FieldPatch::Unchanged,
                                status: FieldPatch::Set("running".into()),
                                blocks: FieldPatch::Set(vec![ToolCallBlock::Terminal {
                                    terminal_id: "term-sub-1".into(),
                                }]),
                                locations: FieldPatch::Unchanged,
                                raw_input: FieldPatch::Unchanged,
                                raw_output: FieldPatch::Unchanged,
                                cancellable: FieldPatch::Set(true),
                            }),
                        }),
                    },
                ],
                window,
                cx,
            );
            this.inspect_subagent(Some("sub-1".into()), cx);
        });
        window.render_frame(cx);

        // Plan bar must display the viewed subagent's plan (root has no plans)
        assert!(window.find("plan-header-label").visible());

        // Cancelling a tool call or terminal while inspecting sub-1 must target sub-1
        chat.update(cx, |this, cx| {
            this.cancel_tool_call("tc-sub-1".into(), cx);
            this.cancel_terminal("term-sub-1".into(), cx);
        });
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::RespondElicitation {
            request_id: 99,
            decision: ElicitationDecision::Decline,
        }
    ));
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::CancelToolCall {
            session_id: Some(sid),
            tool_call_id,
        } if sid == "sub-1" && tool_call_id == "tc-sub-1"
    ));
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::CancelTerminal {
            session_id: Some(sid),
            terminal_id,
        } if sid == "sub-1" && terminal_id == "term-sub-1"
    ));

    let _ = std::fs::remove_file(&settings_path);
    let _ = std::fs::remove_file(&profiles_path);
}

#[gpui_kit::test]
fn transcript_copy_buttons_and_composer_attachments_work(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "agentpool-ui-test-batch1-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg.clone()),
                    test_settings("batch1"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "TestAgent".into(),
                    agent_version: None,
                    session_id: "s-b1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.active_thread_entity().update(cx, |thread, _| {
                thread.push_user_message("Hello world", vec![]);
            });
            this.handle_agent_event(
                AgentEvent::AgentMessageChunk {
                    message_id: "m-1".into(),
                    text: "Reply **markdown**".into(),
                },
                window,
                cx,
            );
            let len = this.active_thread_entity().read(cx).entries().len();
            this.active_session_mut()
                .scroller
                .update(cx, |s, cx| s.reset(len, cx));
        });
        window.render_frame(cx);

        // Copy buttons are rendered for both user and assistant messages
        assert!(window.find("user-copy-0").visible());
        assert!(window.find("assistant-copy-1").visible());
        assert!(window.find("composer-dropzone").visible());
        assert!(window.find("paste-clipboard-attachment").visible());

        // Clicking assistant copy copies the exact markdown response
        window.click("assistant-copy-1", cx);
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert_eq!(copied, "Reply **markdown**");

        // Deduplicating dropped/attached file paths
        chat.update(cx, |this, cx| {
            this.attach_files(
                vec![PathBuf::from("/tmp/a.rs"), PathBuf::from("/tmp/a.rs")],
                cx,
            );
        });
        assert_eq!(
            chat.read(cx).active_session().attached_files,
            vec![PathBuf::from("/tmp/a.rs")]
        );

        // Clipboard image paste writes a temp PNG and attaches it
        let png_img = gpui_kit::Image::from_bytes(
            gpui_kit::ImageFormat::Png,
            vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        );
        cx.write_to_clipboard(gpui_kit::ClipboardItem::from(
            gpui_kit::ClipboardEntry::Image(png_img),
        ));
        let pasted = chat.update(cx, |this, cx| this.paste_clipboard_attachment(cx));
        assert!(pasted);
    })
    .unwrap();

    cx.run_until_parked();

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        let attached = &chat.read(cx).active_session().attached_files;
        assert_eq!(attached.len(), 2, "expected original file + pasted PNG");
        assert_eq!(
            attached[1].extension().and_then(|e| e.to_str()),
            Some("png")
        );
        assert!(attached[1].exists());
        let _ = std::fs::remove_file(&attached[1]);
    })
    .unwrap();

    let _ = std::fs::remove_file(&tmp_cfg);
}

#[gpui_kit::test]
fn in_transcript_search_and_narrow_window_auto_collapse(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    // 1. In-transcript search (Cmd/Ctrl+F), match navigation, highlight badges, and Esc close
    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "agentpool-ui-test-batch2-search-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg.clone()),
                    test_settings("batch2-search"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "TestAgent".into(),
                    agent_version: None,
                    session_id: "s-search".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.active_thread_entity().update(cx, |thread, _| {
                thread.push_user_message("Explain tokio vs smol runtime", vec![]);
            });
            this.handle_agent_event(
                AgentEvent::AgentMessageChunk {
                    message_id: "m-1".into(),
                    text: "We use smol exclusively — zero tokio.".into(),
                },
                window,
                cx,
            );
            this.active_thread_entity().update(cx, |thread, _| {
                thread.push_user_message("Great, thanks!", vec![]);
            });
            let len = this.active_thread_entity().read(cx).entries().len();
            this.active_session_mut()
                .scroller
                .update(cx, |s, cx| s.reset(len, cx));
            this.open_transcript_search(window, cx);
        });
        window.render_frame(cx);

        assert!(window.find("transcript-search-bar").visible());

        chat.update(cx, |this, cx| {
            this.update_transcript_search_query("smol".into(), cx);
        });
        window.render_frame(cx);

        {
            let session = chat.read(cx).active_session();
            assert_eq!(session.search_matches.len(), 2);
            assert_eq!(session.search_cursor, 0);
            assert_eq!(session.active_search_entry_ix(), Some(0));
        }

        // Next match advances to entry 1, then wraps back to 0
        window.click("transcript-search-next", cx);
        window.render_frame(cx);
        assert_eq!(chat.read(cx).active_session().search_cursor, 1);

        window.click("transcript-search-next", cx);
        window.render_frame(cx);
        assert_eq!(chat.read(cx).active_session().search_cursor, 0);

        // Close button dismisses search cleanly
        window.click("transcript-search-close", cx);
        window.render_frame(cx);
        assert!(!chat.read(cx).active_session().search_open);
        assert!(window.try_find("transcript-search-bar").is_none());
    })
    .unwrap();

    // 2. Opening in a narrow window (< 840px) auto-collapses the sidebar without mutating settings
    let (req_tx2, _req_rx2) = unbounded::<AgentRequest>();
    let (_ev_tx2, ev_rx2) = unbounded::<AgentEvent>();
    let narrow_opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            gpui_kit::point(px(0.), px(0.)),
            size(px(760.), px(620.)),
        ))),
        ..Default::default()
    };
    let (narrow_win, narrow_chat) = cx.update(|cx| {
        gpui_kit::open_window(narrow_opts, cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg.clone()),
                    test_settings("batch2-narrow"),
                    req_tx2,
                    ev_rx2,
                    window,
                    cx,
                )
            })
        })
        .expect("narrow window opens")
    });

    cx.update_window(narrow_win, |_, window, cx| {
        window.render_frame(cx);
        let state = narrow_chat.read(cx);
        assert!(
            !state.sidebar_open,
            "sidebar must auto-collapse below 840px"
        );
        assert!(state.narrow_auto_collapsed);
        assert!(
            state.settings_store.settings().sidebar_open,
            "persisted sidebar_open preference must stay true"
        );
    })
    .unwrap();

    let _ = std::fs::remove_file(&tmp_cfg);
}

#[gpui_kit::test]
fn auth_status_badge_and_llm_providers_sheet_work(cx: &mut TestAppContext) {
    use crate::services::agent::{
        AuthAccountUi, AuthStateUi, AuthStatusInfo, LlmProtocolUi, ProviderCurrentConfigUi,
        ProviderInfoUi,
    };

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "agentpool-ui-test-batch3-ext-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg.clone()),
                    test_settings("batch3-ext"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::Connected {
                        agent_name: "ExtAgent".into(),
                        agent_version: None,
                        session_id: "s-ext".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo {
                            can_auth_status: true,
                            can_session_status: true,
                            can_session_options: true,
                            can_llm_providers: true,
                            ..Default::default()
                        },
                    },
                    AgentEvent::AuthStatusUpdated(AuthStatusInfo {
                        state: AuthStateUi::Authenticated,
                        accounts: vec![AuthAccountUi {
                            label: "Claude Max".into(),
                            description: None,
                            active: Some(true),
                            name: None,
                            email: Some("dev@example.com".into()),
                            organization: None,
                        }],
                    }),
                    AgentEvent::ProvidersListed(vec![
                        ProviderInfoUi {
                            provider_id: "main".into(),
                            supported: vec![LlmProtocolUi::Anthropic, LlmProtocolUi::OpenAi],
                            required: true,
                            current: Some(ProviderCurrentConfigUi {
                                api_type: LlmProtocolUi::Anthropic,
                                base_url: "https://api.anthropic.com".into(),
                            }),
                        },
                        ProviderInfoUi {
                            provider_id: "secondary".into(),
                            supported: vec![LlmProtocolUi::OpenAi],
                            required: false,
                            current: Some(ProviderCurrentConfigUi {
                                api_type: LlmProtocolUi::OpenAi,
                                base_url: "https://api.openai.com/v1".into(),
                            }),
                        },
                    ]),
                ],
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // StatusBar shows auth account badge and TitleBar shows Providers button
        assert!(window.find("status-auth-badge").visible());
        assert!(window.find("open-llm-providers").visible());

        // Open Providers sheet, verify required vs optional disable button, and click Disable on secondary
        window.click("open-llm-providers", cx);
        window.render_frame(cx);
        assert!(window.find("providers-sheet").visible());
        assert!(window.try_find("provider-disable-0").is_none());
        assert!(window.find("provider-disable-1").visible());

        window.click("provider-disable-1", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // First request is the refresh triggered by opening the sheet; second is DisableProvider("secondary")
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::ListProviders
    ));
    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::DisableProvider { provider_id } if provider_id == "secondary"
    ));

    let _ = std::fs::remove_file(&tmp_cfg);
}

#[gpui_kit::test]
fn everyday_ergonomics_at_files_history_filter_reconnect_and_font_scale(cx: &mut TestAppContext) {
    use crate::services::agent::{AgentLaunchTarget, SessionActivity};
    use crate::settings::FontScale;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let ws_dir = std::env::temp_dir().join(format!(
        "agentpool-ui-test-everyday-ws-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&ws_dir);
    std::fs::create_dir_all(ws_dir.join("src")).unwrap();
    std::fs::write(ws_dir.join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(ws_dir.join("Cargo.toml"), "[package]").unwrap();

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = ws_dir.join("agents.json");

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: ws_dir.clone(),
                    },
                    AgentProfileStore::empty(tmp_cfg.clone()),
                    test_settings("everyday"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        // Connect via command so last_connect_target is recorded
        chat.update(cx, |this, cx| {
            this.command_input
                .update(cx, |i, cx| i.set_value("mock-acp", window, cx));
            this.connect_agent(cx);
        });
        assert!(matches!(
            req_rx.try_recv().unwrap(),
            AgentRequest::Connect {
                target: AgentLaunchTarget::CommandLine(cmd),
                ..
            } if cmd == "mock-acp"
        ));

        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::Connected {
                        agent_name: "MockAgent".into(),
                        agent_version: None,
                        session_id: "s-orig".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo::default(),
                    },
                    AgentEvent::SessionsListed {
                        sessions: vec![
                            SessionSummary {
                                session_id: "s-orig".into(),
                                cwd: ws_dir.clone(),
                                additional_directories: Vec::new(),
                                title: Some("Refactor OAuth".into()),
                                updated_at: None,
                                archived: false,
                            },
                            SessionSummary {
                                session_id: "s-other".into(),
                                cwd: ws_dir.clone(),
                                additional_directories: Vec::new(),
                                title: Some("Fix CSS".into()),
                                updated_at: None,
                                archived: false,
                            },
                        ],
                        next_cursor: None,
                        append: false,
                    },
                ],
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // 1. Sidebar session filter narrows visible rows
        assert!(window.find("sidebar-session-filter").visible());
        let filter_input = chat.read(cx).sidebar_search_input.clone();
        filter_input.update(cx, |i, cx| i.set_value("OAuth", window, cx));
        window.render_frame(cx);
        assert!(window.try_find(("session-select", 0usize)).is_some());
        assert!(window.try_find(("session-select", 1usize)).is_none());

        // 2. Prompt history Up/Down navigation
        let composer_input = chat.read(cx).active_session().text_input.clone();
        composer_input.update(cx, |ta, cx| ta.set_value("first question", window, cx));
        chat.update(cx, |this, cx| {
            this.submit_prompt(window, cx);
            this.handle_agent_event(
                AgentEvent::SessionState(SessionActivity::Idle { stop_reason: None }),
                window,
                cx,
            );
        });
        composer_input.update(cx, |ta, cx| ta.set_value("second question", window, cx));
        chat.update(cx, |this, cx| {
            this.submit_prompt(window, cx);
            this.handle_agent_event(
                AgentEvent::SessionState(SessionActivity::Idle { stop_reason: None }),
                window,
                cx,
            );
        });
        chat.update(cx, |this, cx| {
            assert!(this.composer_history_prev(window, cx));
            assert_eq!(
                this.active_session().text_input.read(cx).text().to_string(),
                "second question"
            );
            assert!(this.composer_history_prev(window, cx));
            assert_eq!(
                this.active_session().text_input.read(cx).text().to_string(),
                "first question"
            );
            assert!(this.composer_history_next(window, cx));
            assert_eq!(
                this.active_session().text_input.read(cx).text().to_string(),
                "second question"
            );
            assert!(this.composer_history_next(window, cx));
            assert_eq!(
                this.active_session().text_input.read(cx).text().to_string(),
                ""
            );
        });
        assert!(matches!(
            req_rx.try_recv().unwrap(),
            AgentRequest::Prompt { .. }
        ));
        assert!(matches!(
            req_rx.try_recv().unwrap(),
            AgentRequest::Prompt { .. }
        ));

        // 3. Inline @file mention triggers scan & attaches selected workspace file
        composer_input.update(cx, |ta, cx| ta.set_value("inspect @main", window, cx));
    })
    .unwrap();

    cx.run_until_parked();

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("at-file-ac-popup").visible());
        window.click(("at-file-ac-row", 0usize), cx);
        window.render_frame(cx);

        let attached = &chat.read(cx).active_session().attached_files;
        assert_eq!(attached, &vec![ws_dir.join("src/main.rs")]);
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "inspect "
        );

        // 4. FontScale updates GPUI theme font_size
        chat.update(cx, |this, cx| {
            let mut updated = this.settings_store.settings().clone();
            updated.font_scale = FontScale::Large;
            this.apply_settings(updated, window, cx);
        });
        assert_eq!(
            gpui_kit::component::ActiveTheme::theme(cx).font_size,
            px(16.0)
        );

        // 5. Disconnect -> Reconnect banner -> Reconnect auto-resumes `s-orig`
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Disconnected {
                    reason: Some("process exited".into()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.find("reconnect-agent").visible());
        window.click("reconnect-agent", cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::Connect {
            target: AgentLaunchTarget::CommandLine(cmd),
            ..
        } if cmd == "mock-acp"
    ));

    // When Connected arrives with a new session ID, client automatically resumes `s-orig`
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "MockAgent".into(),
                    agent_version: None,
                    session_id: "s-fresh".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().unwrap(),
        AgentRequest::ResumeSession { session_id, .. } if session_id == "s-orig"
    ));

    let _ = std::fs::remove_dir_all(&ws_dir);
}

#[gpui_kit::test]
fn image_lightbox_and_agent_binary_availability_work(cx: &mut TestAppContext) {
    use gpui_kit::ClipboardEntry;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "agentpool-ui-test-lightbox-avail-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp_cfg);

    let mut store = AgentProfileStore::empty(tmp_cfg.clone());
    let existing_exe = std::env::current_exe().expect("current test binary path");
    store.upsert(AgentProfile::custom(
        "ready-agent",
        "Ready Agent",
        existing_exe,
        vec![],
        std::collections::BTreeMap::new(),
    ));
    store.upsert(AgentProfile::custom(
        "missing-agent",
        "Missing Agent",
        "definitely-not-a-real-binary-xyz-999",
        vec![],
        std::collections::BTreeMap::new(),
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    store,
                    test_settings("lightbox-avail"),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    // 1x1 valid PNG (transparent pixel)
    const ONE_BY_ONE_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

    // 1. Inline assistant image opens full-size lightbox, copies image to clipboard, and closes
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "MockAgent".into(),
                    agent_version: None,
                    session_id: "s-img".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::AgentImageChunk {
                    message_id: "m-img-1".into(),
                    mime_type: "image/png".into(),
                    data_base64: ONE_BY_ONE_PNG_B64.into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert!(window.find("assistant-img-0-0").visible());
        window.click("assistant-img-0-0", cx);
        window.render_frame(cx);

        assert!(window.find("image-lightbox").visible());
        assert!(window.find("lightbox-copy-image").visible());
        assert!(window.find("lightbox-save-image").visible());
        window.click("lightbox-copy-image", cx);
        window.render_frame(cx);

        let copied = cx.read_from_clipboard().expect("clipboard populated");
        assert!(
            copied
                .entries()
                .iter()
                .any(|e| matches!(e, ClipboardEntry::Image(_))),
            "expected ClipboardEntry::Image after clicking Copy image"
        );

        window.click("lightbox-close", cx);
        window.render_frame(cx);
        assert!(window.try_find("image-lightbox").is_none());

        // 2. Agents Manager shows Ready vs Not on PATH indicators computed off-thread
        chat.update(cx, |this, cx| {
            this.open_agents_manager_sheet(window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();

    cx.run_until_parked();

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find(("agent-profile-ready", 0usize)).visible());
        assert!(window.find(("agent-profile-missing", 1usize)).visible());
    })
    .unwrap();

    let _ = std::fs::remove_file(&tmp_cfg);
}

#[gpui_kit::test]
fn directory_grouping_per_folder_new_session_and_per_session_cwd_work(cx: &mut TestAppContext) {
    use crate::settings::SessionGrouping;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir = std::env::temp_dir().join(format!(
        "agentpool-ui-test-dir-group-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    let dir_a = base_dir.join("repo-alpha");
    let dir_b = base_dir.join("repo-beta");
    let extra_dir = base_dir.join("shared-lib");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::create_dir_all(&extra_dir).unwrap();
    std::fs::write(dir_a.join("alpha.rs"), "fn alpha() {}\n").unwrap();
    std::fs::write(dir_b.join("beta.rs"), "fn beta() {}\n").unwrap();

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = base_dir.join("agents.json");
    let settings_path = base_dir.join("settings.json");

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: dir_a.clone(),
                    },
                    AgentProfileStore::empty(tmp_cfg.clone()),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    // 1. Default grouping is ByDirectory, renders collapsible groups + additional_directories badge
    cx.update_window(window_handle, |_, window, cx| {
        assert_eq!(
            chat.read(cx).session_grouping(),
            SessionGrouping::ByDirectory
        );
        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::Connected {
                        agent_name: "MockAgent".into(),
                        agent_version: None,
                        session_id: "s-alpha".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo::default(),
                    },
                    AgentEvent::SessionCreated {
                        session_id: "s-beta".into(),
                        cwd: Some(dir_b.clone()),
                        config_options: vec![],
                        available_commands: vec![],
                        delegation_id: None,
                    },
                    AgentEvent::SessionsListed {
                        sessions: vec![
                            SessionSummary {
                                session_id: "s-alpha".into(),
                                cwd: dir_a.clone(),
                                additional_directories: vec![extra_dir.clone()],
                                title: Some("Alpha Work".into()),
                                updated_at: None,
                                archived: false,
                            },
                            SessionSummary {
                                session_id: "s-beta".into(),
                                cwd: dir_b.clone(),
                                additional_directories: Vec::new(),
                                title: Some("Beta Work".into()),
                                updated_at: None,
                                archived: false,
                            },
                        ],
                        next_cursor: None,
                        append: false,
                    },
                ],
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert!(window.find(("sidebar-dir-toggle", 0usize)).visible());
        assert!(window.find(("sidebar-dir-toggle", 1usize)).visible());
        assert!(window.find(("session-extra-dirs", 0usize)).visible());
        assert!(window.find(("session-select", 0usize)).visible());
        assert!(window.find(("session-select", 1usize)).visible());

        // Collapse group 0 -> only group 1's session remains rendered (at index 0)
        window.click(("sidebar-dir-toggle", 0usize), cx);
        window.render_frame(cx);
        assert!(window.find(("session-select", 0usize)).visible());
        assert!(window.try_find(("session-select", 1usize)).is_none());
    })
    .unwrap();

    // Verify collapsed directory group persisted to settings.json
    cx.run_until_parked();
    let collapsed_saved = AppSettingsStore::load_from(settings_path.clone());
    assert_eq!(
        collapsed_saved.settings().collapsed_dir_groups,
        vec![dir_a.clone()]
    );

    cx.update_window(window_handle, |_, window, cx| {
        // Re-expand group 0
        window.click(("sidebar-dir-toggle", 0usize), cx);
        window.render_frame(cx);
        assert!(window.find(("session-select", 1usize)).visible());

        // 2. Per-folder '+' on group 1 emits NewSession targeting dir_b
        window.click("sidebar-dir-new-1", cx);
        window.render_frame(cx);

        // 3. Toggling grouping switches to Flat and persists to settings.json
        window.click("sidebar-toggle-grouping", cx);
        window.render_frame(cx);
        assert_eq!(chat.read(cx).session_grouping(), SessionGrouping::Flat);
        assert!(window.try_find(("sidebar-dir-toggle", 0usize)).is_none());

        // 4. Active session is s-beta (cwd = dir_b, even though conn.cwd = dir_a):
        // typing `@beta` scans dir_b and resolves to dir_b/beta.rs!
        let composer = chat.read(cx).active_session().text_input.clone();
        composer.update(cx, |ta, cx| ta.set_value("check @beta", window, cx));
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().expect("expected per-folder NewSession"),
        AgentRequest::NewSession { cwd: Some(ref d), .. } if d == &dir_b
    ));

    cx.run_until_parked();

    let reloaded = AppSettingsStore::load_from(settings_path.clone());
    assert_eq!(reloaded.settings().session_grouping, SessionGrouping::Flat);
    assert!(reloaded.settings().collapsed_dir_groups.is_empty());

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("at-file-ac-popup").visible());
        window.click(("at-file-ac-row", 0usize), cx);
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx).active_session().attached_files,
            vec![dir_b.join("beta.rs")]
        );

        // 5. Auto-connect on startup connects default saved profile when enabled and skips when disabled
        chat.update(cx, |this, cx| {
            this.upsert_agent_profile(
                AgentProfile::custom(
                    "default-agent",
                    "Default Agent",
                    "agentpool",
                    vec!["serve-acp".into()],
                    std::collections::BTreeMap::new(),
                ),
                window,
                cx,
            )
            .unwrap();
            this.settings_store
                .settings_mut()
                .auto_connect_default_agent = false;
            this.maybe_auto_connect_on_startup(None, cx);
        });
        assert!(req_rx.try_recv().is_err());

        chat.update(cx, |this, cx| {
            this.settings_store
                .settings_mut()
                .auto_connect_default_agent = true;
            this.maybe_auto_connect_on_startup(None, cx);
        });
    })
    .unwrap();

    assert!(matches!(
        req_rx.try_recv().expect("expected auto-connect request"),
        AgentRequest::Connect {
            target: AgentLaunchTarget::Profile { ref name, .. },
            ..
        } if name == "Default Agent"
    ));

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn browses_mcp_registry_configures_required_inputs_and_saves_presets(cx: &mut TestAppContext) {
    use crate::services::agent::McpServerConfig;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir =
        std::env::temp_dir().join(format!("agentpool-ui-test-mcp-reg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();
    let cfg_path = base_dir.join("agents.json");
    let settings_path = base_dir.join("settings.json");

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: base_dir.clone(),
                    },
                    AgentProfileStore::empty(cfg_path.clone()),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    let seeded_registry: mcp_registry::ServerListResponse = serde_json::from_str(
        r#"{
          "servers": [
            {
              "server": {
                "name": "io.example/docs-remote",
                "title": "Docs Remote",
                "description": "Zero-config hosted docs MCP server",
                "version": "1.0.0",
                "remotes": [
                  { "type": "streamable-http", "url": "https://docs.example.com/mcp" }
                ]
              },
              "_meta": {
                "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true }
              }
            },
            {
              "server": {
                "name": "io.example/github-tools",
                "title": "GitHub Tools",
                "description": "Requires a personal access token",
                "version": "0.9.0",
                "packages": [
                  {
                    "registryType": "npm",
                    "identifier": "@example/mcp-github",
                    "version": "0.9.0",
                    "transport": { "type": "stdio" },
                    "environmentVariables": [
                      { "name": "GITHUB_TOKEN", "isRequired": true, "isSecret": true, "description": "PAT" }
                    ]
                  }
                ]
              },
              "_meta": {
                "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true }
              }
            }
          ]
        }"#,
    )
    .expect("valid seeded registry JSON");

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.mcp_registry_cache = seeded_registry.servers;
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "MockAgent".into(),
                    agent_version: None,
                    session_id: "s-1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo {
                        can_mcp_acp: true,
                        can_mcp_http: true,
                        can_mcp_stdio: true,
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
            this.open_session_setup_sheet(window, cx);
        });
        window.render_frame(cx);

        // Switch to MCP Registry tab
        assert!(window.find("setup-tab-registry").visible());
        window.click("setup-tab-registry", cx);
        window.render_frame(cx);

        assert!(window.find(("mcp-registry-row", 0usize)).visible());
        assert!(window.find(("mcp-registry-row", 1usize)).visible());

        // 1. Add zero-config HTTP server directly
        window.click("setup-mcp-registry-add-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("setup-mcp-registry-config-panel").is_none());

        // 2. Click Configure on server with required GITHUB_TOKEN -> fill & confirm
        window.click("setup-mcp-registry-add-1", cx);
        window.render_frame(cx);
        assert!(window.find("setup-mcp-registry-config-panel").visible());

        // Focus field input and enter token
        window.click(("setup-mcp-reg-field-input", 0usize), cx);
        window.input("ghp_test_secret", cx);
        window.render_frame(cx);

        window.click("setup-mcp-registry-confirm", cx);
        window.render_frame(cx);
        assert!(window.try_find("setup-mcp-registry-config-panel").is_none());

        // 3. Save presets
        window.click("setup-save", cx);
        window.render_frame(cx);

        let servers = &chat.read(cx).session_setup.mcp_servers;
        assert_eq!(servers.len(), 2);
        assert!(matches!(
            &servers[0],
            McpServerConfig::Http { name, url, .. }
                if name == "docs-remote" && url == "https://docs.example.com/mcp"
        ));
        assert!(matches!(
            &servers[1],
            McpServerConfig::Acp { name, command, env, .. }
                if name == "github-tools"
                    && command == &PathBuf::from("npx")
                    && env.get("GITHUB_TOKEN").map(String::as_str) == Some("ghp_test_secret")
        ));
    })
    .unwrap();

    cx.run_until_parked();
    let reloaded = AppSettingsStore::load_from(settings_path);
    assert_eq!(reloaded.settings().mcp_server_presets.len(), 2);

    let _ = std::fs::remove_dir_all(&base_dir);
}

/// Live end-to-end headless GPUI UI smoke test wired directly to the real `handle_outgoing`
/// ACP v2 worker spawning `agentpool serve-acp` with an isolated in-memory `TestModel`.
///
/// Exercises real GPUI rendering, AccessKit unique ID invariants, live prompt streaming,
/// sidebar grouping toggle, Command Palette with real slash commands, and clean disconnect —
/// with zero computer-use / X11 dependencies.
///
/// Run with:
/// `cargo test live_smoke -- --ignored --nocapture`
#[gpui_kit::test]
#[ignore = "spawns live agentpool serve-acp inside headless GPUI window"]
fn live_smoke_real_agentpool_serve_acp_full_ui(cx: &mut TestAppContext) {
    use std::time::{Duration, Instant};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir =
        std::env::temp_dir().join(format!("agentpool-rs-live-smoke-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    let ws_dir = base_dir.join("workspace");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let smoke_yml = base_dir.join("smoke_agent.yml");
    std::fs::write(
        &smoke_yml,
        "storage:\n  providers:\n    - type: memory\nagents:\n  smoke_agent:\n    type: native\n    model: test\n",
    )
    .unwrap();

    let (ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let (_dummy_ev_tx, dummy_ev_rx) = unbounded::<AgentEvent>();
    let (req_tx, req_rx) = unbounded::<AgentRequest>();

    // Run real ACP subprocess worker on a real OS thread (TestAppContext's scheduler requires
    // all GPUI task wakeups to originate on the test thread, so we pump `ev_rx` into `ChatAI`
    // directly from the test thread below).
    let worker_thread = std::thread::spawn(move || {
        smol::block_on(crate::handler::handle_outgoing(req_rx, ev_tx));
    });

    let mut profiles = AgentProfileStore::empty(base_dir.join("agents.json"));
    profiles.upsert(AgentProfile::custom(
        "smoke",
        "AgentPool Smoke",
        "agentpool",
        vec![
            "serve-acp".into(),
            smoke_yml.display().to_string(),
            "--agent".into(),
            "smoke_agent".into(),
            "--max-protocol".into(),
            "2".into(),
            "--no-skills".into(),
            "--debug-commands".into(),
        ],
        std::collections::BTreeMap::new(),
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: ws_dir.clone(),
                    },
                    profiles,
                    AppSettingsStore::empty(base_dir.join("settings.json")),
                    req_tx.clone(),
                    dummy_ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    let drain_events = |ev_rx: &async_channel::Receiver<AgentEvent>| -> Vec<AgentEvent> {
        let mut batch = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            batch.push(ev);
        }
        batch
    };

    // 1. Trigger startup auto-connect to the default profile
    eprintln!("[live-ui] triggering auto-connect");
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.maybe_auto_connect_on_startup(None, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();

    // Wait for live Connected state while rendering real GPUI frames
    let connect_deadline = Instant::now() + Duration::from_secs(30);
    let mut connected = false;
    while Instant::now() < connect_deadline {
        let batch = drain_events(&ev_rx);
        let state = cx
            .update_window(window_handle, |_, window, cx| {
                if !batch.is_empty() {
                    chat.update(cx, |this, cx| this.handle_agent_events(batch, window, cx));
                }
                window.render_frame(cx);
                let conn = chat.read(cx).active_connection();
                (conn.is_connected(), conn.last_error.clone())
            })
            .unwrap();
        cx.run_until_parked();
        if let Some(err) = state.1 {
            panic!("live UI smoke connect failed: {err}");
        }
        if state.0 {
            connected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        connected,
        "timed out waiting for live agent Connected in UI"
    );
    eprintln!("[live-ui] connected & rendered!");

    // 2. Type a prompt and click Send in the real composer UI
    cx.update_window(window_handle, |_, window, cx| {
        let composer = chat.read(cx).active_session().text_input.clone();
        composer.update(cx, |ta, cx| {
            ta.set_value("Hello from live headless GPUI UI", window, cx);
        });
        window.render_frame(cx);
        window.click("send", cx);
        window.render_frame(cx);
    })
    .unwrap();
    eprintln!("[live-ui] clicked send");

    // Wait for assistant reply + Idle state, rendering real frames throughout streaming
    let turn_deadline = Instant::now() + Duration::from_secs(30);
    let mut turn_done = false;
    while Instant::now() < turn_deadline {
        let batch = drain_events(&ev_rx);
        let (entry_count, is_running, last_err) = cx
            .update_window(window_handle, |_, window, cx| {
                if !batch.is_empty() {
                    chat.update(cx, |this, cx| this.handle_agent_events(batch, window, cx));
                }
                window.render_frame(cx);
                let conn = chat.read(cx).active_connection();
                let t = conn.active_session().thread.read(cx);
                (t.entries().len(), t.is_running(), conn.last_error.clone())
            })
            .unwrap();
        cx.run_until_parked();
        if let Some(err) = last_err {
            panic!("live UI smoke prompt error: {err}");
        }
        if entry_count >= 2 && !is_running {
            turn_done = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        turn_done,
        "timed out waiting for live assistant reply to settle in UI"
    );
    eprintln!("[live-ui] prompt settled & rendered!");

    // 3. Exercise real UI chrome with live agent data: grouping toggle + Command Palette + Disconnect
    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-toggle-grouping", cx);
        window.render_frame(cx);
        window.click("sidebar-toggle-grouping", cx);
        window.render_frame(cx);

        window.click("open-command-palette", cx);
        window.render_frame(cx);
        assert!(window.find("command-palette").visible());
        window.press("escape", cx);
        window.render_frame(cx);

        window.click("disconnect-agent", cx);
        window.render_frame(cx);
    })
    .unwrap();
    eprintln!("[live-ui] clicked disconnect");

    let disc_deadline = Instant::now() + Duration::from_secs(10);
    let mut disconnected = false;
    while Instant::now() < disc_deadline {
        let batch = drain_events(&ev_rx);
        let is_conn = cx
            .update_window(window_handle, |_, window, cx| {
                if !batch.is_empty() {
                    chat.update(cx, |this, cx| this.handle_agent_events(batch, window, cx));
                }
                window.render_frame(cx);
                chat.read(cx).active_connection().is_connected()
            })
            .unwrap();
        cx.run_until_parked();
        if !is_conn {
            disconnected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        disconnected,
        "expected clean disconnect in live UI smoke test"
    );
    eprintln!("[live-ui] disconnected cleanly!");

    req_tx.close();
    let _ = worker_thread.join();
    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn remote_agent_profile_create_connect_and_quick_url_routing(cx: &mut TestAppContext) {
    use crate::services::agent::AgentSource;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir =
        std::env::temp_dir().join(format!("agentpool-ui-test-remote-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();
    let cfg_path = base_dir.join("agents.json");
    let settings_path = base_dir.join("settings.json");

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: base_dir.clone(),
                    },
                    AgentProfileStore::empty(cfg_path.clone()),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.open_agents_manager_sheet(window, cx);
        });
        window.render_frame(cx);

        // Switch form to Remote URL mode
        window.click("agent-form-mode-remote", cx);
        window.render_frame(cx);

        window.click("agent-form-name-input", cx);
        window.input("Contexter Server", cx);
        window.click("agent-form-url-input", cx);
        window.input("wss://contexter.example/acp", cx);
        window.click("agent-form-token-input", cx);
        window.input("secret-tok", cx);
        window.render_frame(cx);

        window.click("agent-form-save", cx);
        window.render_frame(cx);

        // Remote badge appears without Not on PATH warning
        assert!(window.find(("agent-profile-remote", 0usize)).visible());
        assert!(window.try_find(("agent-profile-missing", 0usize)).is_none());

        // Click Connect on saved remote profile
        window.click("agent-profile-connect-0", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // Verify persisted AgentSource::Remote on disk
    let reloaded = AgentProfileStore::load_from(cfg_path);
    assert_eq!(reloaded.profiles().len(), 1);
    assert!(matches!(
        &reloaded.profiles()[0].source,
        AgentSource::Remote { url, bearer_token, .. }
            if url == "wss://contexter.example/acp" && bearer_token.as_deref() == Some("secret-tok")
    ));

    // Verify AgentRequest::Connect carries AgentLaunchTarget::Remote
    let first_req = req_rx.try_recv().expect("expected connect request");
    assert!(matches!(
        first_req,
        AgentRequest::Connect {
            target: AgentLaunchTarget::Remote { ref name, ref url, ref bearer_token, .. },
            ..
        } if name == "Contexter Server"
            && url == "wss://contexter.example/acp"
            && bearer_token.as_deref() == Some("secret-tok")
    ));

    // Verify quick-connect URL auto-routes to AgentLaunchTarget::Remote
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.command_input.update(cx, |input, cx| {
                input.set_value("http://localhost:8765/acp", window, cx);
            });
            this.connect_agent(cx);
        });
    })
    .unwrap();

    let second_req = req_rx.try_recv().expect("expected quick URL connect");
    assert!(matches!(
        second_req,
        AgentRequest::Connect {
            target: AgentLaunchTarget::Remote { ref url, bearer_token: None, .. },
            ..
        } if url == "http://localhost:8765/acp"
    ));

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn skills_inspector_and_composer_chip_open_skill_md_in_file_viewer(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir =
        std::env::temp_dir().join(format!("agentpool-ui-test-skills-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    let skill_dir = base_dir.join(".agents/skills/rust-review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_md = skill_dir.join("SKILL.md");
    std::fs::write(
        &skill_md,
        "---\nname: rust-review\ndescription: Review Rust code for safety\n---\n# Rust Review\nCheck clippy.\n",
    )
    .unwrap();

    let cfg_path = base_dir.join("agents.json");
    let settings_path = base_dir.join("settings.json");

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: base_dir.clone(),
                    },
                    AgentProfileStore::empty(cfg_path.clone()),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "MockAgent".into(),
                    agent_version: None,
                    session_id: "s-skills".into(),
                    config_options: vec![],
                    available_commands: vec![SlashCommandUi {
                        name: "rust-review".into(),
                        description: "Review Rust code".into(),
                        input_hint: None,
                        is_skill: true,
                        path: Some(skill_md.clone()),
                    }],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.attach_skill("rust-review".into(), cx);
        });
        window.render_frame(cx);

        // 1. Clicking attached skill chip opens SKILL.md in file viewer sheet
        assert!(window.find(("composer-skill-inspect", 0usize)).visible());
        window.click(("composer-skill-inspect", 0usize), cx);
        window.render_frame(cx);
        assert!(window.find("file-viewer-path").visible());

        // 2. Open Skills Inspector sheet and click Inspect button
        chat.update(cx, |this, cx| {
            this.open_skills_inspector_sheet(window, cx);
        });
        window.render_frame(cx);
        assert!(window.find("skills-inspector-sheet").visible());
        assert!(window.find(("skill-inspector-row", 0usize)).visible());

        window.click("skill-inspect-btn-0", cx);
        window.render_frame(cx);
        assert!(window.find("file-viewer-path").visible());
    })
    .unwrap();

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn dock_workspace_splits_sessions_subagents_toggles_debug_log_and_docks_file_viewer(
    cx: &mut TestAppContext,
) {
    use crate::services::agent::SessionActivity;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir = std::env::temp_dir().join(format!(
        "agentpool-ui-test-dock-workspace-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();
    let sample_rs = base_dir.join("sample.rs");
    std::fs::write(&sample_rs, "pub fn hello() -> &'static str { \"dock\" }\n").unwrap();

    let cfg_path = base_dir.join("agents.json");
    let settings_path = base_dir.join("settings.json");

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: base_dir.clone(),
                    },
                    AgentProfileStore::empty(cfg_path.clone()),
                    AppSettingsStore::empty(settings_path.clone()),
                    req_tx.clone(),
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        // Seed 2 open sessions + a subagent on session 1
        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::Connected {
                        agent_name: "DockMock".into(),
                        agent_version: Some("1.0".into()),
                        session_id: "s-1".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo::default(),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-1".into(),
                        event: Box::new(AgentEvent::AgentMessageChunk {
                            message_id: "m-1".into(),
                            text: "Primary session transcript".into(),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-1".into(),
                        event: Box::new(AgentEvent::SubagentUpdated {
                            session_id: "sub-1".into(),
                            parent_session_id: "s-1".into(),
                            title: FieldPatch::Set("Code Auditor".into()),
                            description: FieldPatch::Set("Reviews diffs".into()),
                            state: FieldPatch::Set(SessionActivity::Idle { stop_reason: None }),
                            cwd: FieldPatch::Unchanged,
                            cancellable: FieldPatch::Set(true),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-1".into(),
                        event: Box::new(AgentEvent::SubagentEvent {
                            session_id: "sub-1".into(),
                            event: Box::new(AgentEvent::AgentMessageChunk {
                                message_id: "sub-m-1".into(),
                                text: "Subagent findings ready".into(),
                            }),
                        }),
                    },
                    AgentEvent::SessionCreated {
                        session_id: "s-2".into(),
                        cwd: Some(base_dir.clone()),
                        config_options: vec![],
                        available_commands: vec![],
                        delegation_id: None,
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-2".into(),
                        event: Box::new(AgentEvent::AgentMessageChunk {
                            message_id: "m-2".into(),
                            text: "Second session transcript".into(),
                        }),
                    },
                ],
                window,
                cx,
            );
            // Focus s-1 in Primary pane
            this.focus_open_session("s-1", cx);
        });
        window.render_frame(cx);

        // 1. Primary pane visible; bottom debug log dock closed by default
        assert!(window.find("dock-session-primary").visible());
        assert!(!chat.read(cx).is_debug_log_dock_open(cx));
        assert!(window.try_find("dock-debug-log-panel").is_none());

        // 2. Open s-2 in a side-by-side split pane and send a prompt directly from it
        let conn_id = chat.read(cx).active_connection_id;
        chat.update(cx, |this, cx| {
            this.open_session_in_split(conn_id, "s-2".into(), None, window, cx);
        });
        window.render_frame(cx);
        assert!(window.find("dock-session-primary").visible());
        assert!(window.find("dock-session-pinned-1").visible());

        window.click("pinned-input-wrap-1", cx);
        window.input("Hello from split pane", cx);
        window.render_frame(cx);
        window.click("pinned-send-1", cx);
        window.render_frame(cx);

        // 3. Open subagent sub-1 side-by-side in its own pinned pane
        chat.update(cx, |this, cx| {
            this.open_session_in_split(conn_id, "s-1".into(), Some("sub-1".into()), window, cx);
        });
        window.render_frame(cx);
        assert!(window.find("dock-session-pinned-2").visible());

        // 4. Toggle Bottom ACP Debug Log dock open, filter entries, and hide
        chat.update(cx, |this, cx| {
            this.toggle_debug_log_dock(window, cx);
        });
        window.render_frame(cx);
        assert!(chat.read(cx).is_debug_log_dock_open(cx));
        assert!(window.find("dock-debug-log-panel").visible());
        assert!(chat.read(cx).settings_store.settings().bottom_dock_open);
        assert!(window.find("debug-filter-all").visible());
        assert!(window.find("debug-filter-out").visible());

        // Filter to Outgoing -> shows the prompt we sent from the split pane
        window.click("debug-filter-out", cx);
        window.render_frame(cx);
        assert!(window.find("debug-filter-count").visible());
        assert!(window.find(("debug-entry", 0usize)).visible());

        // Filter by text query matching nothing -> shows filtered empty hint
        window.click("debug-filter-input", cx);
        window.input("no-such-rpc-event", cx);
        window.render_frame(cx);
        assert!(window.find("debug-empty").visible());

        window.click("debug-log-hide", cx);
        window.render_frame(cx);
        assert!(!chat.read(cx).is_debug_log_dock_open(cx));
        assert!(!chat.read(cx).settings_store.settings().bottom_dock_open);

        // 5. Open a file in the docked Right FileViewerPanel
        chat.update(cx, |this, cx| {
            this.open_file_location(sample_rs.clone(), Some(1), window, cx);
        });
        window.render_frame(cx);
        assert!(window.find("dock-file-viewer-panel").visible());
        assert!(window.find("file-viewer-path").visible());
        assert!(window.find("file-viewer-copy-path").visible());
    })
    .unwrap();

    // Verify prompt dispatched from pinned split pane targeted s-2!
    let mut saw_split_prompt = false;
    while let Ok(req) = req_rx.try_recv() {
        if matches!(
            req,
            AgentRequest::Prompt {
                session_id: Some(ref sid),
                ref content,
                ..
            } if sid == "s-2" && content == "Hello from split pane"
        ) {
            saw_split_prompt = true;
        }
    }
    assert!(
        saw_split_prompt,
        "expected AgentRequest::Prompt targeted to s-2 from pinned split pane"
    );

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn voice_input_settings_presets_and_dictation_lifecycle(cx: &mut TestAppContext) {
    use crate::settings::{GROQ_STT_ENDPOINT, GROQ_STT_MODEL, SpeechBackend};
    use gpui_kit::component::speech::{SpeechError, SpeechEvent};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "agentpool-ui-test-voice-{}.json",
        std::process::id()
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("voice"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "VoiceAgent".into(),
                    agent_version: Some("1.0".into()),
                    session_id: "s-voice".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Composer renders the voice control immediately
        assert!(window.find("composer-speech-control").visible());

        // Open Settings -> select Whisper API -> apply Groq preset -> Save
        chat.update(cx, |this, cx| this.open_settings_sheet(window, cx));
        window.render_frame(cx);
        window.click("settings-speech-openai", cx);
        window.render_frame(cx);
        assert!(window.find("settings-speech-preset-groq").visible());
        window.click("settings-speech-preset-groq", cx);
        window.render_frame(cx);
        window.click("settings-save-btn", cx);
        window.render_frame(cx);

        {
            let guard = chat.read(cx);
            assert_eq!(
                guard.settings_store.settings().speech.backend,
                SpeechBackend::OpenAiCompatible
            );
            assert_eq!(
                guard.settings_store.settings().speech.endpoint_url,
                GROQ_STT_ENDPOINT
            );
            assert_eq!(guard.settings_store.settings().speech.model, GROQ_STT_MODEL);
            assert!(
                guard.speech_state.read(cx).has_recognizer(),
                "OpenAI-compatible recognizer should be active on all platforms"
            );
        }

        // Dictation lifecycle: preserves existing prefix, live partial updates, final commits
        chat.update(cx, |this, cx| {
            this.active_session().text_input.update(cx, |input, cx| {
                input.set_value("Please refactor", window, cx)
            });
            this.handle_speech_event(&SpeechEvent::Started, window, cx);
            this.handle_speech_event(&SpeechEvent::Partial("the parser".into()), window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "Please refactor the parser"
        );

        chat.update(cx, |this, cx| {
            this.handle_speech_event(&SpeechEvent::Final("the parser module.".into()), window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "Please refactor the parser module."
        );

        // Cancel restores pre-dictation draft
        chat.update(cx, |this, cx| {
            this.handle_speech_event(&SpeechEvent::Started, window, cx);
            this.handle_speech_event(&SpeechEvent::Partial("discarded words".into()), window, cx);
            this.handle_speech_event(&SpeechEvent::Cancelled, window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string(),
            "Please refactor the parser module."
        );

        // Error surfaces inline banner and can be dismissed
        chat.update(cx, |this, cx| {
            this.handle_speech_event(&SpeechEvent::Error(SpeechError::NoInputDevice), window, cx);
        });
        window.render_frame(cx);
        assert!(window.find("composer-voice-error-bar").visible());
        window.click("composer-voice-error-dismiss", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-voice-error-bar").is_none());

        // Switching to Audio Clip backend also keeps a valid cross-platform recognizer
        chat.update(cx, |this, cx| this.open_settings_sheet(window, cx));
        window.render_frame(cx);
        window.click("settings-speech-audio-clip", cx);
        window.render_frame(cx);
        window.click("settings-save-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx).settings_store.settings().speech.backend,
            SpeechBackend::AudioClip
        );
        assert!(chat.read(cx).speech_state.read(cx).has_recognizer());
    })
    .unwrap();
}

#[gpui_kit::test]
fn workspace_mcp_toggle_starts_server_syncs_snapshot_and_executes_ui_actions(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir =
        std::env::temp_dir().join(format!("agentpool-ui-test-wmcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).expect("create temp workspace");
    let sample_file = base_dir.join("main.rs");
    std::fs::write(&sample_file, "fn main() {\n    println!(\"mcp!\");\n}\n")
        .expect("write sample file");

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = base_dir.join("agents.json");

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: base_dir.clone(),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("wmcp"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    let (http_url, bearer_token) = cx
        .update_window(window_handle, |_, window, cx| {
            chat.update(cx, |this, cx| {
                this.handle_agent_event(
                    AgentEvent::Connected {
                        agent_name: "TestAgent".into(),
                        agent_version: Some("1.0".into()),
                        session_id: "s-1".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo {
                            can_mcp_http: true,
                            can_mcp_acp: true,
                            ..Default::default()
                        },
                    },
                    window,
                    cx,
                );
                this.handle_agent_event(
                    AgentEvent::SessionsListed {
                        sessions: vec![
                            SessionSummary {
                                session_id: "s-1".into(),
                                cwd: base_dir.clone(),
                                additional_directories: vec![],
                                title: Some("Primary Session".into()),
                                updated_at: None,
                                archived: false,
                            },
                            SessionSummary {
                                session_id: "s-2".into(),
                                cwd: base_dir.clone(),
                                additional_directories: vec![],
                                title: Some("Secondary Session".into()),
                                updated_at: None,
                                archived: false,
                            },
                        ],
                        next_cursor: None,
                        append: false,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);

            // Initially off (opt-in)
            assert!(
                !chat
                    .read(cx)
                    .settings_store
                    .settings()
                    .workspace_mcp_enabled
            );
            assert!(chat.read(cx).workspace_mcp_http.is_none());

            // Open Context & MCP Servers sheet, toggle Built-in Workspace MCP on, Save & Start New Session
            window.click("open-session-setup", cx);
            window.render_frame(cx);
            assert!(window.find("setup-workspace-mcp-card").visible());
            window.click("setup-workspace-mcp-toggle", cx);
            window.render_frame(cx);
            window.click("setup-save-new-session", cx);
            window.render_frame(cx);

            let guard = chat.read(cx);
            assert!(guard.settings_store.settings().workspace_mcp_enabled);
            let http = guard
                .workspace_mcp_http
                .as_ref()
                .expect("loopback HTTP server started");
            (http.url().to_string(), http.bearer_token().to_string())
        })
        .unwrap();

    // NewSession request carries workspace_mcp target with the running loopback URL & token
    let mut saw_workspace_mcp_setup = false;
    while let Ok(req) = req_rx.try_recv() {
        if let AgentRequest::NewSession { setup, .. } = req
            && let Some(wmcp) = setup.workspace_mcp
        {
            assert_eq!(wmcp.http_url.as_deref(), Some(http_url.as_str()));
            assert_eq!(
                wmcp.http_bearer_token.as_deref(),
                Some(bearer_token.as_str())
            );
            saw_workspace_mcp_setup = true;
        }
    }
    assert!(
        saw_workspace_mcp_setup,
        "expected AgentRequest::NewSession to include workspace_mcp target"
    );

    // Call the live loopback HTTP MCP server: list_sessions + open_file_in_viewer + open_session_in_split
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let auth_value = format!("Bearer {bearer_token}");

    let mut sessions_resp = agent
        .post(&http_url)
        .header("Content-Type", "application/json")
        .header("Authorization", &auth_value)
        .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_sessions","arguments":{}}}"#)
        .expect("list_sessions HTTP call");
    assert_eq!(sessions_resp.status().as_u16(), 200);
    let sessions_json: serde_json::Value =
        serde_json::from_str(&sessions_resp.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(
        sessions_json["result"]["structuredContent"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let open_file_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "open_file_in_viewer",
            "arguments": { "path": "main.rs", "line": 2 }
        }
    })
    .to_string();
    let open_file_resp = agent
        .post(&http_url)
        .header("Content-Type", "application/json")
        .header("Authorization", &auth_value)
        .send(&open_file_body)
        .expect("open_file_in_viewer HTTP call");
    assert_eq!(open_file_resp.status().as_u16(), 200);

    let split_resp = agent
        .post(&http_url)
        .header("Content-Type", "application/json")
        .header("Authorization", &auth_value)
        .send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"open_session_in_split","arguments":{"session_id":"s-2"}}}"#)
        .expect("open_session_in_split HTTP call");
    assert_eq!(split_resp.status().as_u16(), 200);

    // Let the foreground workspace_mcp_rx task drain and verify BOTH dock panels opened!
    cx.run_until_parked();
    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.find("dock-file-viewer-panel").visible(),
            "open_file_in_viewer MCP tool should open the right FileViewerPanel"
        );
        assert!(
            chat.read(cx)
                .open_pinned_panes
                .keys()
                .any(|k| k.session_id == "s-2"),
            "open_session_in_split MCP tool should pin s-2 into a split pane"
        );

        // Toggle back off -> stops loopback HTTP server cleanly
        window.click("open-session-setup", cx);
        window.render_frame(cx);
        window.click("setup-workspace-mcp-toggle", cx);
        window.render_frame(cx);
        window.click("setup-save", cx);
        window.render_frame(cx);
        assert!(
            !chat
                .read(cx)
                .settings_store
                .settings()
                .workspace_mcp_enabled
        );
        assert!(chat.read(cx).workspace_mcp_http.is_none());
        assert!(chat.read(cx).session_setup.workspace_mcp.is_none());
    })
    .unwrap();

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn workspace_mcp_phase2_read_session_and_cross_agent_delegation_end_to_end(
    cx: &mut TestAppContext,
) {
    use crate::services::agent::SessionActivity;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir =
        std::env::temp_dir().join(format!("agentpool-ui-test-wmcp-p2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).expect("create temp dir");

    let (req_tx_1, _req_rx_1) = unbounded::<AgentRequest>();
    let (_ev_tx_1, ev_rx_1) = unbounded::<AgentEvent>();
    let (req_tx_2, req_rx_2) = unbounded::<AgentRequest>();
    let (_ev_tx_2, ev_rx_2) = unbounded::<AgentEvent>();
    let tmp_cfg = base_dir.join("agents.json");

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: base_dir.clone(),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("wmcp-p2"),
                    req_tx_1,
                    ev_rx_1,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    let (conn2_id, workspace_mcp_server) = cx
        .update_window(window_handle, |_, window, cx| {
            // Connect Agent A on conn 1
            chat.update(cx, |this, cx| {
                this.handle_agent_event(
                    AgentEvent::Connected {
                        agent_name: "Agent A".into(),
                        agent_version: Some("1.0".into()),
                        session_id: "s-a1".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo {
                            can_mcp_http: true,
                            can_mcp_acp: true,
                            ..Default::default()
                        },
                    },
                    window,
                    cx,
                );
            });

            // Add & connect Agent B on conn 2 with an existing transcript message
            let c2 = chat.update(cx, |this, cx| {
                let c2 = this.add_connection_with_channels(
                    base_dir.clone(),
                    req_tx_2,
                    ev_rx_2,
                    window,
                    cx,
                );
                this.handle_agent_event_for(
                    c2,
                    AgentEvent::Connected {
                        agent_name: "Agent B".into(),
                        agent_version: Some("2.0".into()),
                        session_id: "s-b1".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo::default(),
                    },
                    window,
                    cx,
                );
                this.handle_agent_event_for(
                    c2,
                    AgentEvent::SessionEvent {
                        session_id: "s-b1".into(),
                        event: Box::new(AgentEvent::AgentMessageChunk {
                            message_id: "m-b1".into(),
                            text: "Prior finding from Agent B".into(),
                        }),
                    },
                    window,
                    cx,
                );
                // Switch focus back to Agent A (conn 1)
                this.switch_connection(1, cx);
                c2
            });
            window.render_frame(cx);

            // Enable Workspace MCP + Cross-Agent Delegation via the Context sheet UI
            window.click("open-session-setup", cx);
            window.render_frame(cx);
            window.click("setup-workspace-mcp-toggle", cx);
            window.render_frame(cx);
            assert!(
                window
                    .find("setup-workspace-mcp-delegation-toggle")
                    .visible()
            );
            window.click("setup-workspace-mcp-delegation-toggle", cx);
            window.render_frame(cx);
            window.click("setup-save", cx);
            window.render_frame(cx);

            let guard = chat.read(cx);
            assert!(guard.settings_store.settings().workspace_mcp_enabled);
            assert!(
                guard
                    .settings_store
                    .settings()
                    .workspace_mcp_allow_delegation
            );
            assert!(guard.workspace_mcp_server.allow_delegation());
            assert!(guard.workspace_mcp_http.is_some());
            (c2, guard.workspace_mcp_server.clone())
        })
        .unwrap();

    // 1. Test `read_session` asynchronously on GPUI's deterministic scheduler
    let srv_read = workspace_mcp_server.clone();
    let read_task = cx.background_executor.spawn(async move {
        srv_read
            .handle_jsonrpc_value(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "read_session",
                    "arguments": { "session_id": "s-b1" }
                }
            }))
            .await
            .expect("read_session reply")
    });
    cx.run_until_parked();
    let read_json = smol::block_on(read_task);
    assert_eq!(read_json["result"]["isError"], false);
    assert_eq!(
        read_json["result"]["structuredContent"]["messages"][0]["text"],
        "Prior finding from Agent B"
    );

    // 2. Test `ask_agent` targeting "Agent B": opens fresh session with workspace_mcp=None,
    //    auto-pins split pane, dispatches prompt, streams response, returns outcome on Idle!
    let srv_ask = workspace_mcp_server.clone();
    let ask_task = cx.background_executor.spawn(async move {
        srv_ask
            .handle_jsonrpc_value(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "ask_agent",
                    "arguments": {
                        "target": "Agent B",
                        "prompt": "Review auth.rs",
                        "open_in_split": true
                    }
                }
            }))
            .await
            .expect("ask_agent reply")
    });
    cx.run_until_parked();

    // Verify AgentRequest::NewSession on conn 2 has depth=1 recursion guard (`workspace_mcp: None`)
    // and is tagged with the delegation it belongs to.
    let delegation_id = match req_rx_2.try_recv().expect("expected NewSession on conn 2") {
        AgentRequest::NewSession {
            setup,
            delegation_id,
            ..
        } => {
            assert!(
                setup.workspace_mcp.is_none(),
                "depth=1 guard MUST strip workspace_mcp from delegated child session!"
            );
            delegation_id.expect("delegated NewSession must carry its delegation_id")
        }
        other => panic!("unexpected request on conn 2 before NewSession: {other:?}"),
    };

    // A session the user creates on conn 2 meanwhile (untagged) must not be taken for the
    // delegated one: no prompt is injected into it and no split pane is pinned for it.
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event_for(
                conn2_id,
                AgentEvent::SessionCreated {
                    session_id: "s-user".into(),
                    cwd: Some(base_dir.clone()),
                    config_options: vec![],
                    available_commands: vec![],
                    delegation_id: None,
                },
                window,
                cx,
            );
        });
        let guard = chat.read(cx);
        assert!(
            !guard
                .open_pinned_panes
                .keys()
                .any(|k| k.conn_id == conn2_id && k.session_id == "s-user"),
            "a user-created session must not be pinned as the delegated session"
        );
    })
    .unwrap();
    assert!(
        req_rx_2.try_recv().is_err(),
        "no prompt may be dispatched into the user's own new session"
    );

    // Simulate Agent B creating `s-delegated` -> ChatAI auto-opens split pane and dispatches prompt
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event_for(
                conn2_id,
                AgentEvent::SessionCreated {
                    session_id: "s-delegated".into(),
                    cwd: Some(base_dir.clone()),
                    config_options: vec![],
                    available_commands: vec![],
                    delegation_id: Some(delegation_id),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let guard = chat.read(cx);
        assert!(
            guard
                .open_pinned_panes
                .keys()
                .any(|k| k.conn_id == conn2_id && k.session_id == "s-delegated"),
            "delegated session should be auto-pinned in a split pane"
        );
        assert_eq!(
            guard
                .connection_by_id(conn2_id)
                .and_then(|c| c.active_session_id.as_deref()),
            Some("s-user"),
            "a background delegated session must not switch conn 2's focused session"
        );
    })
    .unwrap();

    // Verify Prompt dispatched to `s-delegated`
    match req_rx_2
        .try_recv()
        .expect("expected delegated Prompt on conn 2")
    {
        AgentRequest::Prompt {
            session_id,
            content,
            ..
        } => {
            assert_eq!(session_id.as_deref(), Some("s-delegated"));
            assert_eq!(content, "Review auth.rs");
        }
        other => panic!("unexpected request on conn 2: {other:?}"),
    }

    // Stream Agent B's response + Idle -> unblocks `ask_agent` task!
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_events_for(
                conn2_id,
                vec![
                    AgentEvent::SessionEvent {
                        session_id: "s-delegated".into(),
                        event: Box::new(AgentEvent::SessionState(SessionActivity::Running)),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-delegated".into(),
                        event: Box::new(AgentEvent::AgentMessageChunk {
                            message_id: "m-del-1".into(),
                            text: "Found 1 missing nonce check in auth.rs.".into(),
                        }),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-delegated".into(),
                        event: Box::new(AgentEvent::SessionState(SessionActivity::Idle {
                            stop_reason: Some("end_turn".into()),
                        })),
                    },
                ],
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();

    let ask_json = smol::block_on(ask_task);
    assert_eq!(ask_json["result"]["isError"], false);
    assert_eq!(
        ask_json["result"]["structuredContent"]["status"],
        "completed"
    );
    assert_eq!(
        ask_json["result"]["structuredContent"]["session_id"],
        "s-delegated"
    );
    assert_eq!(
        ask_json["result"]["structuredContent"]["response_text"],
        "Found 1 missing nonce check in auth.rs."
    );

    // 3. Test `cancel_agent_task` dispatches AgentRequest::Cancel on conn 2
    let srv_cancel = workspace_mcp_server.clone();
    let cancel_task = cx.background_executor.spawn(async move {
        srv_cancel
            .handle_jsonrpc_value(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "cancel_agent_task",
                    "arguments": {
                        "connection_id": conn2_id,
                        "session_id": "s-delegated"
                    }
                }
            }))
            .await
            .expect("cancel_agent_task reply")
    });
    cx.run_until_parked();
    let cancel_json = smol::block_on(cancel_task);
    assert_eq!(cancel_json["result"]["isError"], false);
    assert!(matches!(
        req_rx_2.try_recv().expect("expected Cancel on conn 2"),
        AgentRequest::Cancel { session_id: Some(sid) } if sid == "s-delegated"
    ));

    // 4. Depth = 1 guard: an explicit `session_id` is only accepted for sessions opened by
    //    `ask_agent` (a user session may carry the workspace MCP server and `ask_agent`).
    let ask_explicit = |id: u64, sid: &'static str| {
        let srv = workspace_mcp_server.clone();
        cx.background_executor.spawn(async move {
            srv.handle_jsonrpc_value(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": "ask_agent",
                    "arguments": {
                        "target": "Agent B",
                        "prompt": "Follow up",
                        "session_id": sid,
                        "open_in_split": false,
                        "timeout_secs": 30
                    }
                }
            }))
            .await
            .expect("ask_agent reply")
        })
    };
    let user_task = ask_explicit(13, "s-b1");
    cx.run_until_parked();
    let user_json = smol::block_on(user_task);
    assert_eq!(user_json["result"]["isError"], true, "{user_json}");
    assert!(
        req_rx_2.try_recv().is_err(),
        "nothing may be sent into a user session"
    );

    let follow_up = ask_explicit(14, "s-delegated");
    cx.run_until_parked();
    match req_rx_2
        .try_recv()
        .expect("expected follow-up Prompt on conn 2")
    {
        AgentRequest::Prompt { session_id, .. } => {
            assert_eq!(session_id.as_deref(), Some("s-delegated"));
        }
        other => panic!("unexpected request on conn 2: {other:?}"),
    }

    // 5. Closing the target connection fails its pending delegation at once instead of
    //    letting the caller wait for the timeout.
    cx.update_window(window_handle, |_, _window, cx| {
        chat.update(cx, |this, cx| this.close_connection(conn2_id, cx));
    })
    .unwrap();
    cx.run_until_parked();
    let closed_json = smol::block_on(follow_up);
    assert_eq!(closed_json["result"]["isError"], true, "{closed_json}");

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn right_dock_files_tree_and_git_changes_panels_work_end_to_end(cx: &mut TestAppContext) {
    use std::process::{Command, Stdio};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let base_dir = std::env::temp_dir().join(format!(
        "agentpool-ui-test-files-changes-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(base_dir.join("src")).expect("create repo src");
    std::fs::write(
        base_dir.join("src/main.rs"),
        "fn main() { println!(\"v1\"); }\n",
    )
    .expect("write main.rs");

    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(&base_dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "main"]);
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);

    // Introduce a tracked modification and an untracked file
    std::fs::write(
        base_dir.join("src/main.rs"),
        "fn main() { println!(\"v2\"); }\n",
    )
    .expect("modify main.rs");
    std::fs::write(base_dir.join("notes.md"), "# Notes\nLine 2\n").expect("write notes.md");

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = base_dir.join("agents.json");

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: base_dir.clone(),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("files-changes"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    // Connect a dummy agent so composer attachment buttons are enabled
    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "TestAgent".into(),
                    agent_version: Some("1.0".into()),
                    session_id: "s-1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // 1. Open Project Files panel via titlebar button
        window.click("toggle-files-panel", cx);
        window.render_frame(cx);
    })
    .unwrap();

    cx.run_until_parked();

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("dock-files-panel").visible());
        assert!(window.find(("files-tree-row", 0usize)).visible());

        // Expand `src` directory lazily
        window.click(("files-tree-row", 0usize), cx);
        window.render_frame(cx);
    })
    .unwrap();

    cx.run_until_parked();

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        // Row 0 = `src`, Row 1 = `src/main.rs` -> attach to composer and open in viewer!
        assert!(window.find("files-tree-attach-1").visible());
        window.click("files-tree-attach-1", cx);
        window.render_frame(cx);
        assert_eq!(
            chat.read(cx).active_session().attached_files,
            vec![base_dir.join("src/main.rs")]
        );

        // Click `src/main.rs` row -> opens docked FileViewerPanel
        window.click(("files-tree-row", 1usize), cx);
        window.render_frame(cx);
        assert!(window.find("dock-file-viewer-panel").visible());

        // 2. Open Git Changes panel via titlebar button
        window.click("toggle-changes-panel", cx);
        window.render_frame(cx);
    })
    .unwrap();

    cx.run_until_parked();

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("dock-changes-panel").visible());
        assert!(window.find("changes-panel-count").visible());
        // Both `notes.md` and `src/main.rs` appear as changed files
        assert!(window.find(("changes-file-hdr", 0usize)).visible());
        assert!(window.find(("changes-file-hdr", 1usize)).visible());
        assert!(window.find("changes-panel-additions").visible());
        assert!(window.find("changes-panel-deletions").visible());
    })
    .unwrap();

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[gpui_kit::test]
fn context_usage_ring_and_detailed_usage_popover_work(cx: &mut TestAppContext) {
    use crate::services::agent::{
        CostInfo, FieldPatch, SessionActivity, SlashCommandUi, TokenUsageBreakdown,
    };

    cx.update(gpui_kit::init);
    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "agentpool-rs-usage-test-{}.json",
        std::process::id()
    ));

    let (window_handle, chat_entity) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("."),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("usage-popover"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat_entity.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "UsageAgent".into(),
                    agent_version: Some("1.0".into()),
                    session_id: "sess-usage".into(),
                    config_options: vec![],
                    available_commands: vec![SlashCommandUi {
                        name: "compact".into(),
                        description: "Compact conversation history".into(),
                        input_hint: Some("optional focus".into()),
                        is_skill: false,
                        path: None,
                    }],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::UsageUpdated {
                    used: 164_000,
                    size: 200_000,
                    cost: FieldPatch::Set(CostInfo {
                        amount: 0.3125,
                        currency: "USD".into(),
                    }),
                },
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SessionState(SessionActivity::Running),
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::TurnTokenUsage(TokenUsageBreakdown {
                    total_tokens: 12_500,
                    input_tokens: 9_000,
                    output_tokens: 2_000,
                    thought_tokens: Some(1_500),
                    cached_read_tokens: Some(6_400),
                    cached_write_tokens: Some(800),
                }),
                window,
                cx,
            );
            this.handle_agent_event(
                AgentEvent::SessionState(SessionActivity::Idle {
                    stop_reason: Some("EndTurn".into()),
                }),
                window,
                cx,
            );
        });

        window.render_frame(cx);
        assert_eq!(
            chat_entity
                .read(cx)
                .active_thread_entity()
                .read(cx)
                .completed_turns_with_usage(),
            1
        );

        // Both the composer fill ring and status bar usage trigger render
        assert!(window.find("composer-context-ring").visible());
        assert!(window.find("status-usage").visible());
        assert!(window.try_find("composer-usage-popover-card").is_none());

        // Click the composer fill ring to open the detailed usage popover
        window.click("composer-context-ring", cx);
        window.render_frame(cx);
        assert!(window.find("composer-usage-popover-card").visible());
        assert!(window.find("composer-usage-limit-banner").visible());
        assert!(window.find("composer-usage-compact-btn").visible());

        // Clicking Compact inserts `/compact ` into the composer and dismisses the popover
        window.click("composer-usage-compact-btn", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-usage-popover-card").is_none());

        let draft = chat_entity
            .read(cx)
            .active_session()
            .text_input
            .read(cx)
            .text()
            .to_string();
        assert_eq!(draft, "/compact ");
    })
    .unwrap();
}

#[gpui_kit::test]
fn agent_stderr_is_logged_and_explains_a_failed_connection(cx: &mut TestAppContext) {
    use crate::thread::DebugDirection;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg =
        std::env::temp_dir().join(format!("chatai-ui-test-stderr-{}.json", std::process::id()));
    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("stderr"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::Connecting {
                        command: "broken-agent --stdio".into(),
                    },
                    AgentEvent::AgentStderr("starting broken-agent 0.1".into()),
                    AgentEvent::AgentStderr("error: ANTHROPIC_API_KEY is not set".into()),
                    AgentEvent::Disconnected {
                        reason: Some("Process exited with exit status: 1".into()),
                    },
                ],
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // The tail sits under the connection error, newest line last.
        assert!(window.find("agent-stderr-tail").visible());
        let guard = chat.read(cx);
        let conn = guard.active_connection();
        assert_eq!(
            conn.stderr_tail
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "starting broken-agent 0.1",
                "error: ANTHROPIC_API_KEY is not set"
            ]
        );
        // Every line is also in the debug log, under its own direction.
        let log = conn.debug_log.read(cx);
        assert_eq!(
            log.entries()
                .iter()
                .filter(|e| e.direction == DebugDirection::Stderr)
                .count(),
            2
        );
    })
    .unwrap();

    cx.update_window(window_handle, |_, window, cx| {
        window.click("agent-stderr-copy", cx);
        let copied = cx.read_from_clipboard().expect("clipboard populated");
        assert_eq!(
            copied.text().as_deref(),
            Some("starting broken-agent 0.1\nerror: ANTHROPIC_API_KEY is not set")
        );

        // A new launch starts with a clean tail (and no stale banner).
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connecting {
                    command: "broken-agent --stdio".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("agent-stderr-tail").is_none());
        assert!(chat.read(cx).active_connection().stderr_tail.is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn registry_profile_auto_approve_switch_persists_for_known_agents(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-auto-approve-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp_cfg);
    let mut store = AgentProfileStore::empty(tmp_cfg.clone());
    store.upsert(AgentProfile::registry(
        "claude",
        "Claude",
        "claude-acp",
        BTreeMap::new(),
    ));
    store.upsert(AgentProfile::registry(
        "opencode",
        "OpenCode",
        "opencode",
        BTreeMap::new(),
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    store,
                    test_settings("auto-approve"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("open-agents-manager", cx);
        window.render_frame(cx);

        // Claude has a known auto-approve flag: the switch is offered, off by default.
        window.click("agent-profile-edit-0", cx);
        window.render_frame(cx);
        assert!(window.find("agent-form-auto-approve").visible());
        window.click("agent-form-auto-approve", cx);
        window.render_frame(cx);
        window.click("agent-form-save", cx);
        window.render_frame(cx);

        let guard = chat.read(cx);
        let claude = guard.agent_profiles.find("claude").expect("claude profile");
        assert!(claude.auto_approve());
        assert!(matches!(
            claude.to_launch_target().unwrap(),
            AgentLaunchTarget::Registry { ref extra_args, .. }
                if extra_args == &["--dangerously-skip-permissions"]
        ));

        // OpenCode has no known flag: no switch.
        window.click("agent-profile-edit-1", cx);
        window.render_frame(cx);
        assert!(window.try_find("agent-form-auto-approve").is_none());
    })
    .unwrap();

    // Persisted to agents.json.
    let reloaded = AgentProfileStore::load_from(tmp_cfg.clone());
    assert!(reloaded.find("claude").unwrap().auto_approve());
    assert!(!reloaded.find("opencode").unwrap().auto_approve());
    let _ = std::fs::remove_file(&tmp_cfg);
}

/// Typing latency benchmark on the `full` demo scene (not a correctness test).
///
/// Run with `cargo test typing_latency -- --ignored --nocapture` (add `--release` to compare).
/// Each keystroke is followed by a full frame (the harness refreshes, bypassing view caches),
/// so this measures the cost of redrawing the whole workspace per keystroke.
#[gpui_kit::test]
#[ignore]
fn typing_latency_benchmark(cx: &mut TestAppContext) {
    use std::time::Instant;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });
    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            crate::demo::build_demo_view(
                crate::demo::DemoOptions {
                    scene: crate::demo::DemoScene::Full,
                    theme: None,
                },
                window,
                cx,
            )
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        for _ in 0..3 {
            window.render_frame(cx);
        }
        let input = chat.read(cx).active_session().text_input.clone();
        input.update(cx, |state, cx| state.focus(window, cx));
        window.render_frame(cx);

        let text = "the quick brown fox jumps over the lazy dog";
        let started = Instant::now();
        window.input(text, cx);
        let per_key = started.elapsed() / text.len() as u32;

        let started = Instant::now();
        for _ in 0..20 {
            window.render_frame(cx);
        }
        let per_frame = started.elapsed() / 20;
        eprintln!(
            "[typing-latency] {} keystrokes: {per_key:?} per keystroke (incl. frame); idle full frame: {per_frame:?}",
            text.len()
        );
        assert!(
            chat.read(cx)
                .active_session()
                .text_input
                .read(cx)
                .text()
                .to_string()
                .ends_with("lazy dog")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn typing_in_the_composer_redraws_only_the_session_pane(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, _req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg =
        std::env::temp_dir().join(format!("chatai-ui-test-typing-{}.json", std::process::id()));
    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("typing"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_event(
                AgentEvent::Connected {
                    agent_name: "Agent".into(),
                    agent_version: None,
                    session_id: "s-1".into(),
                    config_options: vec![],
                    available_commands: vec![],
                    auth_methods: vec![],
                    capabilities: SessionCapabilitiesInfo::default(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let input = chat.read(cx).active_session().text_input.clone();
        input.update(cx, |state, cx| state.focus(window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();

    // Every panel observes `ChatAI`: a keystroke must only redraw the pane with the composer.
    let chat_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let pane_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let (_chat_observer, _pane_observer) = cx.update(|cx| {
        let counter = chat_notifies.clone();
        let chat_observer = cx.observe(&chat, move |_, _| counter.set(counter.get() + 1));
        let pane_counter = pane_notifies.clone();
        let pane = chat.read(cx).primary_panel.upgrade().expect("primary pane");
        let pane_observer = cx.observe(&pane, move |_, _| pane_counter.set(pane_counter.get() + 1));
        (chat_observer, pane_observer)
    });
    cx.update_window(window_handle, |_, window, cx| window.input("hello", cx))
        .unwrap();
    cx.run_until_parked();

    let typed = cx.update(|cx| {
        chat.read(cx)
            .active_session()
            .text_input
            .read(cx)
            .text()
            .to_string()
    });
    assert_eq!(typed, "hello");
    assert_eq!(
        chat_notifies.get(),
        0,
        "typing must not redraw the whole workspace"
    );
    // GPUI coalesces repeated notifies of one entity within an update, so count >= 1.
    assert!(pane_notifies.get() > 0, "the composer's pane must redraw");
}

#[gpui_kit::test]
fn elicitation_form_enforces_schema_constraints_and_uses_suiting_widgets(cx: &mut TestAppContext) {
    use crate::services::agent::{
        ElicitationDecision, ElicitationField, ElicitationFieldKind, ElicitationModeUi,
        ElicitationValue, PendingElicitation, TextFormat,
    };
    use gpui_kit::component::date_picker::{DatePickerEvent, DateTime as PickerDateTime};

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });
    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-elicit-form-{}.json",
        std::process::id()
    ));
    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    AgentProfileStore::empty(tmp_cfg),
                    test_settings("elicit-form"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    let field = |name: &str, kind: ElicitationFieldKind| ElicitationField {
        name: name.into(),
        label: name.into(),
        description: None,
        required: true,
        kind,
    };
    let fields = vec![
        field(
            "count",
            ElicitationFieldKind::Integer {
                default: None,
                minimum: Some(1),
                maximum: Some(10),
            },
        ),
        field(
            "email",
            ElicitationFieldKind::Text {
                default: None,
                min_length: None,
                max_length: None,
                format: Some(TextFormat::Email),
            },
        ),
        field(
            "due",
            ElicitationFieldKind::Text {
                default: None,
                min_length: None,
                max_length: None,
                format: Some(TextFormat::Date),
            },
        ),
    ];

    cx.update_window(window_handle, |_, window, cx| {
        chat.update(cx, |this, cx| {
            this.handle_agent_events(
                vec![
                    AgentEvent::Connected {
                        agent_name: "FormAgent".into(),
                        agent_version: None,
                        session_id: "s-1".into(),
                        config_options: vec![],
                        available_commands: vec![],
                        auth_methods: vec![],
                        capabilities: SessionCapabilitiesInfo::default(),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "s-1".into(),
                        event: Box::new(AgentEvent::ElicitationRequested(PendingElicitation {
                            request_id: 7,
                            message: "Configure the run".into(),
                            mode: ElicitationModeUi::Form {
                                title: Some("Run".into()),
                                description: None,
                                fields: fields.clone(),
                            },
                        })),
                    },
                ],
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let guard = chat.read(cx);
        let (_, form, _) = guard
            .active_session()
            .active_elicitation
            .as_ref()
            .expect("form elicitation is active");
        assert!(
            form.number_inputs.contains_key("count"),
            "integer gets a NumberInput"
        );
        assert!(
            form.date_pickers.contains_key("due"),
            "date gets a DatePicker"
        );
        assert!(!form.date_pickers.contains_key("email"));
    })
    .unwrap();

    let (questionnaire, picker) = cx.update(|cx| {
        let guard = chat.read(cx);
        let (_, form, _) = guard.active_session().active_elicitation.as_ref().unwrap();
        (form.questionnaire.clone(), form.date_pickers["due"].clone())
    });

    cx.update_window(window_handle, |_, window, cx| {
        // Invalid answers block submission and explain themselves.
        let submitted = questionnaire.update(cx, |q, cx| {
            q.set_input_value("count", "42", window, cx).unwrap();
            q.set_input_value("email", "not-an-email", window, cx)
                .unwrap();
            q.submit(window, cx)
        });
        assert!(!submitted);
        let q = questionnaire.read(cx);
        assert_eq!(
            q.error("count")
                .and_then(|e| e.message())
                .map(|m| m.as_ref()),
            Some("Enter a value between 1 and 10.")
        );
        assert!(
            q.error("email")
                .and_then(|e| e.message())
                .is_some_and(|m| m.contains("email address"))
        );
        assert!(q.error("due").is_some(), "required date is still missing");
        window.render_frame(cx);

        // Picking a date fills in the field's answer (as YYYY-MM-DD).
        let picked = jiff::civil::date(2026, 12, 24).at(0, 0, 0, 0);
        picker.update(cx, |_, cx| {
            cx.emit(DatePickerEvent::Change(PickerDateTime::Single(Some(
                picked,
            ))))
        });
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(window_handle, |_, window, cx| {
        let submitted = questionnaire.update(cx, |q, cx| {
            q.set_input_value("count", "7", window, cx).unwrap();
            q.set_input_value("email", "ada@example.com", window, cx)
                .unwrap();
            q.submit(window, cx)
        });
        assert!(submitted, "valid answers submit");
    })
    .unwrap();
    cx.run_until_parked();

    let response = std::iter::from_fn(|| req_rx.try_recv().ok())
        .find(|req| matches!(req, AgentRequest::RespondElicitation { .. }))
        .expect("the elicitation was answered");
    let AgentRequest::RespondElicitation {
        request_id,
        decision: ElicitationDecision::Accept(values),
    } = response
    else {
        panic!("expected an accepted elicitation, got {response:?}");
    };
    assert_eq!(request_id, 7);
    let mut values = values;
    values.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        values,
        vec![
            ("count".into(), ElicitationValue::Integer(7)),
            ("due".into(), ElicitationValue::String("2026-12-24".into())),
            (
                "email".into(),
                ElicitationValue::String("ada@example.com".into())
            ),
        ]
    );
}

#[gpui_kit::test]
fn profile_local_tools_switch_persists_and_reaches_the_connection(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::actions::init(cx);
        cx.set_reduce_motion(true);
    });

    let (req_tx, req_rx) = unbounded::<AgentRequest>();
    let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "chatai-ui-test-local-tools-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp_cfg);
    let mut store = AgentProfileStore::empty(tmp_cfg.clone());
    store.upsert(AgentProfile::remote(
        "remote",
        "Remote",
        "wss://agent.example/acp",
        None,
        BTreeMap::new(),
    ));

    let (window_handle, chat) = cx.update(|cx| {
        gpui_kit::open_window(test_window_options(), cx, |window, cx| {
            cx.new(|cx| {
                ChatAI::new_with_channels(
                    AcpLaunchConfig {
                        agent_command: None,
                        cwd: PathBuf::from("/workspace"),
                    },
                    store,
                    test_settings("local-tools"),
                    req_tx,
                    ev_rx,
                    window,
                    cx,
                )
            })
        })
        .expect("headless window opens")
    });

    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("open-agents-manager", cx);
        window.render_frame(cx);
        window.click("agent-profile-edit-0", cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("agent-form-local-tools-trust-agent")
                .is_none()
        );
        window.click("agent-form-local-tools", cx);
        window.render_frame(cx);
        // The trust switch appears with Local tools and is off by default.
        assert!(window.find("agent-form-local-tools-trust-agent").visible());
        // The longer form scrolls the Save button out of the small test window.
        window.scroll(
            "agent-form-local-tools-trust-agent",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-2000.))),
            cx,
        );
        window.render_frame(cx);
        window.click("agent-form-save", cx);
        window.render_frame(cx);
        let saved = chat.read(cx).agent_profiles.find("remote").unwrap().clone();
        assert!(saved.local_tools);
        assert!(!saved.local_tools_trust_agent);
    })
    .unwrap();

    let reloaded = AgentProfileStore::load_from(tmp_cfg.clone());
    assert!(reloaded.find("remote").unwrap().local_tools);
    let _ = std::fs::remove_file(&tmp_cfg);

    // Connecting the profile turns the server on for that connection only.
    while req_rx.try_recv().is_ok() {}
    cx.update(|cx| chat.update(cx, |chat, cx| chat.connect_profile_by_id("remote", cx)));
    let mut connect_setup = None;
    while let Ok(req) = req_rx.try_recv() {
        if let AgentRequest::Connect { setup, .. } = req {
            connect_setup = Some(setup);
        }
    }
    let connect_setup = connect_setup.expect("a Connect request");
    assert!(connect_setup.local_tools);
    assert!(!connect_setup.local_tools_trust_agent);
    assert!(!cx.update(|cx| chat.read(cx).session_setup.local_tools));
}
