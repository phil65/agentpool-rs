//! Built-in Rune demo scenes for instant headless `--snap` visual verification and interactive preview.
//!
//! Run any scene headlessly without a display server:
//! ```sh
//! cargo run -- --snap target/rune-snapshots/full.png --scene full
//! cargo run -- --snap target/rune-snapshots/overlays.png --scene overlays
//! cargo run -- --snap target/rune-snapshots/plan-open.png --scene plan-open
//! cargo run -- --snap target/rune-snapshots/subagent.png --scene subagent
//! cargo run -- --snap target/rune-snapshots/palette.png --scene palette
//! cargo run -- --snap target/rune-snapshots/agents.png --scene agents
//! cargo run -- --snap target/rune-snapshots/settings.png --scene settings
//! cargo run -- --snap target/rune-snapshots/disconnected.png --scene disconnected
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use agentpool_core::{
    hooks::Run,
    services::agent::{
        AgentEvent, AgentProfile, AgentProfileStore, AgentSource, AuthAccountUi, AuthStateUi,
        AuthStatusInfo, BackgroundWorkUi, ConfigCategoryUi, ConfigOptionKindUi, ConfigOptionUi,
        ConfigSelectOption, ConnectionStatus, CostInfo, CursorAnchorUi, CursorCapabilitiesUi,
        CursorPositionUi, ElicitationChoice, ElicitationField, ElicitationFieldKind,
        ElicitationModeUi, FieldPatch, McpServerConfig, PendingElicitation, PendingPermission,
        PermissionCommand, PermissionOptionUi, PlanContentUi, PlanItemStatus, PlanItemUi,
        PlanSnapshot, PromptCapabilitiesInfo, PromptSuggestionUi, QuotaMeterUi, QuotaPoolStateUi,
        QuotaPoolUi, SessionActivity, SessionCapabilitiesInfo, SessionSummary, SlashCommandUi,
        TerminalExitInfo, TokenUsageBreakdown, ToolCallBlock, ToolCallLocationUi,
    },
    settings::{AppSettingsStore, McpServerPreset, ThemePreference},
    shared_server::{
        Overview, RunningAgent, RunningPrompt, Script, ScriptState, SharedSession, SharedState,
    },
};
use async_channel::unbounded;
use chrono::{Local, TimeDelta};
use rune::TextEdit;
use schema_form::Form;
use serde_json::json;

use crate::state::{
    ActiveModal, AgentsTab, AppState, ConnectionState, FormModalState, HookPlace, HookView,
    HooksView, InspectorTab, SharedServerView,
};

pub type SceneEntry = (&'static str, fn(&mut AppState));

pub const SCENES: &[SceneEntry] = &[
    ("full", scene_full),
    ("acp-v2", scene_acp_v2),
    ("acp-v2-light", scene_acp_v2_light),
    ("overview", scene_overview),
    ("overview-light", scene_overview_light),
    ("overview-running", scene_overview_running),
    ("split", scene_split),
    ("workspace-tabs", scene_workspace_tabs),
    ("quota", scene_quota),
    ("full-light", scene_full_light),
    ("shell-hover", scene_shell_hover),
    ("long-command", scene_long_command),
    ("long-session", scene_long_session),
    ("strip", scene_strip),
    ("strip-light", scene_strip_light),
    ("strip-hover", scene_strip_hover),
    ("strip-hover-light", scene_strip_hover_light),
    ("strip-running", scene_strip_running),
    ("strip-long", scene_strip_long),
    ("strip-long-hover", scene_strip_long_hover),
    ("mcp-registry", scene_mcp_registry),
    ("mcp-registry-configure", scene_mcp_registry_configure),
    ("activity", scene_activity),
    ("overlays", scene_overlays),
    ("plan-open", scene_plan_open),
    ("subagent", scene_subagent),
    ("subagent-sessions", scene_subagent_sessions),
    ("sketch", scene_sketch),
    ("sketch-light", scene_sketch_light),
    ("palette", scene_palette),
    ("agent-picker", scene_agent_picker),
    ("agents", scene_agents),
    ("agents-edit", scene_agents_edit),
    ("shared-server", scene_shared_server),
    ("shared-server-none", scene_shared_server_none),
    ("shared-sessions", scene_shared_sessions),
    ("shared-sessions-light", scene_shared_sessions_light),
    ("shared-sessions-list", scene_shared_sessions_list),
    ("hooks", scene_hooks),
    ("hooks-none", scene_hooks_none),
    ("setup", scene_setup),
    ("settings", scene_settings),
    ("form", scene_form),
    ("form-problems", scene_form_problems),
    ("disconnected", scene_disconnected),
];

fn reset_isolated_demo_stores(s: &mut AppState, dark: bool) {
    s.demo_mode = true;
    // Presets added in the demo keep their secrets in memory, never in the system keyring.
    agentpool_core::secrets::install_memory_store();
    let tmp = std::env::temp_dir().join("agentpool-rune-demo");
    s.settings_store = AppSettingsStore::load_from(tmp.join("settings.json"));
    s.settings_store.settings_mut().theme = if dark {
        ThemePreference::Dark
    } else {
        ThemePreference::Light
    };
    s.settings_store.settings_mut().mcp_server_presets = vec![
        McpServerPreset::enabled(McpServerConfig::Stdio {
            name: "filesystem".into(),
            command: PathBuf::from("npx"),
            args: vec![
                "-y".into(),
                "@modelcontextprotocol/server-filesystem".into(),
                ".".into(),
            ],
            env: BTreeMap::new(),
        }),
        McpServerPreset::enabled(McpServerConfig::Http {
            name: "context7".into(),
            url: "https://mcp.context7.com/mcp".into(),
            headers: BTreeMap::new(),
        }),
    ];
    s.refresh_mcp_setup();

    s.agent_profiles = AgentProfileStore::empty(tmp.join("agents.json"));
    s.agent_profiles.upsert(AgentProfile {
        id: "claude-acp".into(),
        name: "Claude Code (ACP)".into(),
        icon_path: None,
        source: AgentSource::Custom {
            command: PathBuf::from("claude-agent-acp"),
            args: Vec::new(),
            env: BTreeMap::new(),
        },
        default_config_options: BTreeMap::new(),
        local_tools: false,
        local_tools_trust_agent: false,
        disabled: false,
        permissions: Default::default(),
        secret_keys: Vec::new(),
        bearer_token_in_keyring: false,
    });
    s.agent_profiles.set_default(Some("claude-acp".into()));
    s.agent_profiles.upsert(AgentProfile {
        id: "remote-opencode".into(),
        name: "OpenCode Server (WS)".into(),
        icon_path: None,
        source: AgentSource::Remote {
            url: "wss://agents.internal.dev/acp".into(),
            bearer_token: Some("sk-demo-token".into()),
            headers: BTreeMap::new(),
        },
        default_config_options: BTreeMap::new(),
        local_tools: true,
        local_tools_trust_agent: false,
        disabled: false,
        permissions: Default::default(),
        secret_keys: Vec::new(),
        bearer_token_in_keyring: false,
    });
    s.selected_profile_id = Some("claude-acp".into());
    s.sidebar_pane.set_open(true);
    s.inspector_pane.set_open(false);
    s.active_modal = None;
}

fn demo_capabilities() -> SessionCapabilitiesInfo {
    SessionCapabilitiesInfo {
        can_delete_session: true,
        can_fork_session: true,
        can_resume_session: true,
        can_set_title: true,
        can_archive_session: true,
        can_session_status: true,
        can_session_options: true,
        can_auth_status: true,
        can_quota: false,
        can_llm_providers: true,
        can_additional_directories: true,
        can_system_prompt: true,
        can_system_prompt_override: true,
        can_mcp_stdio: true,
        can_mcp_http: true,
        can_mcp_acp: true,
        steering: None,
        prompt: PromptCapabilitiesInfo {
            image: true,
            audio: true,
            embedded_context: true,
            skill: true,
        },
    }
}

fn seed_rich_connected_workspace(s: &mut AppState, dark: bool) {
    reset_isolated_demo_stores(s, dark);

    let (tx1, _rx1) = unbounded();
    let mut conn1 = ConnectionState::new(
        1,
        "Claude Code (ACP)".into(),
        PathBuf::from("/workspace/agentpool-rs"),
        tx1,
    );
    conn1.active_profile_id = Some("claude-acp".into());
    conn1.set_workspace_files(vec![
        "Cargo.toml".into(),
        "crates/agentpool-core/src/lib.rs".into(),
        "src/main.rs".into(),
        "src/state.rs".into(),
        "src/ui/transcript.rs".into(),
    ]);

    let (tx2, _rx2) = unbounded();
    let mut conn2 = ConnectionState::new(
        2,
        "OpenCode Server".into(),
        PathBuf::from("/workspace/rune-spike"),
        tx2,
    );
    conn2.status = ConnectionStatus::Connected {
        agent_name: "OpenCode".into(),
        agent_version: Some("1.4.2".into()),
        auth_methods: Vec::new(),
    };

    s.connections = vec![conn1, conn2];
    s.active_connection_id = 1;
    s.next_connection_id = 3;
    s.reset_workspace_dock();
    s.settings_store.settings_mut().pinned_session_ids = vec!["sess-arch".into()];

    let caps = demo_capabilities();
    let sid = "sess-arch".to_string();
    let events = vec![
        AgentEvent::Connected {
            agent_name: "Claude Code".into(),
            agent_version: Some("2.1.0".into()),
            session_id: sid.clone(),
            capabilities: caps,
            config_options: vec![
                ConfigOptionUi {
                    id: "model".into(),
                    name: "Model".into(),
                    description: None,
                    category: ConfigCategoryUi::Model,
                    kind: ConfigOptionKindUi::Select {
                        current_value: "claude-sonnet-4-6".into(),
                        options: vec![
                            ConfigSelectOption {
                                value: "claude-sonnet-4-6".into(),
                                name: "Claude Sonnet 4.6".into(),
                                description: None,
                            },
                            ConfigSelectOption {
                                value: "claude-opus-4-6".into(),
                                name: "Claude Opus 4.6".into(),
                                description: None,
                            },
                        ],
                    },
                },
                ConfigOptionUi {
                    id: "mode".into(),
                    name: "Mode".into(),
                    description: Some("How the agent asks before editing files".into()),
                    category: ConfigCategoryUi::Mode,
                    kind: ConfigOptionKindUi::Select {
                        current_value: "code".into(),
                        options: vec![
                            ConfigSelectOption {
                                value: "code".into(),
                                name: "Code".into(),
                                description: None,
                            },
                            ConfigSelectOption {
                                value: "plan".into(),
                                name: "Plan".into(),
                                description: None,
                            },
                        ],
                    },
                },
                ConfigOptionUi {
                    id: "scripts".into(),
                    name: "Scripts".into(),
                    description: Some("Let the agent run TypeScript that calls its tools".into()),
                    category: ConfigCategoryUi::Other,
                    kind: ConfigOptionKindUi::Select {
                        current_value: "off".into(),
                        options: vec![
                            ConfigSelectOption {
                                value: "off".into(),
                                name: "Off".into(),
                                description: None,
                            },
                            ConfigSelectOption {
                                value: "on".into(),
                                name: "On".into(),
                                description: None,
                            },
                        ],
                    },
                },
            ],
            available_commands: vec![
                SlashCommandUi {
                    name: "compact".into(),
                    description: "Summarize older turns to reclaim context window".into(),
                    input_hint: None,
                    is_skill: false,
                    path: None,
                },
                SlashCommandUi {
                    name: "review".into(),
                    description: "Review current git diff for architectural issues".into(),
                    input_hint: Some("[path]".into()),
                    is_skill: false,
                    path: None,
                },
            ],
            auth_methods: Vec::new(),
        },
        AgentEvent::AuthStatusUpdated(AuthStatusInfo {
            state: AuthStateUi::Authenticated,
            accounts: vec![AuthAccountUi {
                label: "phil@agentpool.dev".into(),
                description: Some("Anthropic".into()),
                active: Some(true),
                name: Some("Phil".into()),
                email: Some("phil@agentpool.dev".into()),
                organization: None,
            }],
        }),
        AgentEvent::ProvidersListed(vec![
            agentpool_core::services::agent::ProviderInfoUi {
                provider_id: "anthropic".into(),
                supported: vec![
                    agentpool_core::services::agent::LlmProtocolUi::Anthropic,
                    agentpool_core::services::agent::LlmProtocolUi::Bedrock,
                    agentpool_core::services::agent::LlmProtocolUi::Vertex,
                ],
                required: true,
                current: Some(agentpool_core::services::agent::ProviderCurrentConfigUi {
                    api_type: agentpool_core::services::agent::LlmProtocolUi::Anthropic,
                    base_url: "https://api.anthropic.com".into(),
                }),
            },
            agentpool_core::services::agent::ProviderInfoUi {
                provider_id: "openai".into(),
                supported: vec![
                    agentpool_core::services::agent::LlmProtocolUi::OpenAi,
                    agentpool_core::services::agent::LlmProtocolUi::Azure,
                ],
                required: false,
                current: Some(agentpool_core::services::agent::ProviderCurrentConfigUi {
                    api_type: agentpool_core::services::agent::LlmProtocolUi::OpenAi,
                    base_url: "https://api.openai.com/v1".into(),
                }),
            },
        ]),
        AgentEvent::SessionsListed {
            sessions: vec![
                SessionSummary {
                    session_id: sid.clone(),
                    cwd: PathBuf::from("/workspace/agentpool-rs"),
                    additional_directories: Vec::new(),
                    title: Some("Extract agentpool-core & Rune spike".into()),
                    updated_at: Some("2026-12-09T17:45:00Z".into()),
                    archived: false,
                },
                SessionSummary {
                    session_id: "sess-mcp".into(),
                    cwd: PathBuf::from("/workspace/agentpool-rs"),
                    additional_directories: Vec::new(),
                    title: Some("Local tools MCP approval progress".into()),
                    updated_at: Some("2026-12-09T14:20:00Z".into()),
                    archived: false,
                },
                SessionSummary {
                    session_id: "sess-perf".into(),
                    cwd: PathBuf::from("/workspace/agentpool-rs"),
                    additional_directories: Vec::new(),
                    title: Some("Benchmark typing latency on full scene".into()),
                    updated_at: Some("2026-12-08T19:10:00Z".into()),
                    archived: false,
                },
            ],
            next_cursor: None,
            append: false,
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::SessionInfoUpdated {
                session_id: sid.clone(),
                title: FieldPatch::Set("Extract agentpool-core & Rune spike".into()),
                updated_at: FieldPatch::Unchanged,
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::UsageUpdated {
                used: FieldPatch::Set(48_200),
                size: FieldPatch::Set(200_000),
                cost: FieldPatch::Set(CostInfo {
                    amount: 0.14,
                    currency: "USD".into(),
                }),
                cumulative: FieldPatch::Unchanged,
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::TokenUsage(TokenUsageBreakdown {
                total_tokens: 14_320,
                input_tokens: Some(11_400),
                output_tokens: Some(2_920),
                thought_tokens: Some(640),
                cached_read_tokens: Some(8_100),
                cached_write_tokens: None,
            })),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::PlanUpdated(PlanSnapshot {
                plan_id: "plan-1".into(),
                content: PlanContentUi::Items(vec![
                    PlanItemUi {
                        content: "Extract UI-agnostic agentpool-core crate".into(),
                        status: PlanItemStatus::Completed,
                        priority: "high".into(),
                    },
                    PlanItemUi {
                        content: "Wire Rune frontend with rune-kit + OpenCode theme".into(),
                        status: PlanItemStatus::InProgress,
                        priority: "high".into(),
                    },
                    PlanItemUi {
                        content: "Verify headless --snap PNG renders".into(),
                        status: PlanItemStatus::Pending,
                        priority: "medium".into(),
                    },
                ]),
            })),
        },
    ];
    s.handle_agent_events_for(1, events);

    // Populate transcript entries
    if let Some(sess) = s.active_connection_mut().open_sessions.get_mut(&sid) {
        sess.thread.push_user_message(
            "Split out `agentpool-core` with zero GUI dependencies and wire up a Rune frontend.",
            vec!["Cargo.toml".into()],
        );
    }

    let sample_patch = "\
--- a/Cargo.toml
+++ b/Cargo.toml
@@ -1,4 +1,4 @@
 [workspace]
-members = [\".\", \"crates/mcp-registry\"]
+members = [\".\", \"crates/agentpool-core\", \"crates/mcp-registry\"]
 resolver = \"3\"
";

    let transcript_events = vec![
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::AgentThoughtChunk {
                message_id: "msg-1".into(),
                text: "Checking dependency graph: `services/`, `thread/`, `settings`, `persistence`, `notifications`, `speech`, and `mermaid` can all live in `agentpool-core` with zero GUI crates.".into(),
            }),
        },
        demo_tool(&sid, "tc-read-1", "Read crates/agentpool-core/src/lib.rs", "read", None),
        demo_tool(&sid, "tc-read-2", "Read src/main.rs", "read", None),
        demo_tool(&sid, "tc-grep", "grep \"gpui_kit::\" crates/agentpool-core", "search", None),
        demo_tool(
            &sid,
            "tc-scan",
            "`cd crates && rg -l 'gpui' --type rust | xargs wc -l | sort -n | tail -5`",
            "execute",
            Some(r#"{"command": "cd crates && rg -l 'gpui' --type rust | xargs wc -l | sort -n | tail -5", "description": "Find remaining GUI imports"}"#),
        ),
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: "msg-1".into(),
                text: "## Core / UI Separation Complete\n\n`agentpool-core` compiles and runs **157 headless tests** with zero GUI dependencies:\n\n```mermaid\nflowchart LR\n  Core[agentpool-core] --> GPUI[GPUI Shell]\n  Core --> Rune[Rune Frontend]\n  Core --> MCP[Workspace & Local MCP]\n```\n\nHere is the updated workspace diff and test verification:".into(),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::ToolCallUpdate {
                id: "tc-diff".into(),
                title: FieldPatch::Set("Edit Cargo.toml".into()),
                name: None,
                kind: FieldPatch::Set("edit".into()),
                status: FieldPatch::Set("completed".into()),
                blocks: FieldPatch::Set(vec![ToolCallBlock::Diff {
                    patch: Some(sample_patch.into()),
                    changed_files: 1,
                }]),
                locations: FieldPatch::Set(vec![ToolCallLocationUi {
                    path: "Cargo.toml".into(),
                    line: Some(2),
                }]),
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(false),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::TerminalUpdated {
                terminal_id: "term-1".into(),
                command: FieldPatch::Set("cargo test -p agentpool-core".into()),
                cwd: FieldPatch::Set("/workspace/agentpool-rs".into()),
                output: FieldPatch::Unchanged,
                exit_status: FieldPatch::Set(TerminalExitInfo {
                    exit_code: Some(0),
                    signal: None,
                }),
                size: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(false),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::TerminalOutputChunk {
                terminal_id: "term-1".into(),
                bytes: b"\x1b[32mrunning 159 tests\x1b[0m\r\ntest result: \x1b[1;32mok\x1b[0m. 157 passed; 0 failed; 2 ignored\r\n".to_vec(),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::ToolCallUpdate {
                id: "tc-term".into(),
                title: FieldPatch::Set("Run cargo test -p agentpool-core".into()),
                name: None,
                kind: FieldPatch::Set("execute".into()),
                status: FieldPatch::Set("completed".into()),
                blocks: FieldPatch::Set(vec![ToolCallBlock::Terminal {
                    terminal_id: "term-1".into(),
                }]),
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(false),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::SubagentUpdated {
                parent_session_id: sid.clone(),
                session_id: "sub-audit".into(),
                title: FieldPatch::Set("Audit widget gaps".into()),
                description: FieldPatch::Set("Inspecting rune-kit components vs gpui-kit".into()),
                state: FieldPatch::Set(SessionActivity::Idle {
                    stop_reason: Some("end_turn".into()),
                }),
                cwd: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(false),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::SubagentEvent {
                session_id: "sub-audit".into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "sub-m1".into(),
                    text: "Verified `rune-kit` exports: `SplitView`, `Sidebar`, `Markdown`, `DiffView`, `AnsiLog`, `Dialog`, `Select`, `DateTimeField`, and `rune-mermaid`.".into(),
                }),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::PromptSuggestionsUpdated(vec![
                "Add split-pane diff toggle".into(),
                "Wire voice input via cpal".into(),
                "Export transcript as Markdown".into(),
            ])),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::SessionState(SessionActivity::Idle {
                stop_reason: Some("end_turn".into()),
            })),
        },
    ];
    s.handle_agent_events_for(1, transcript_events);

    // Keep existing transcript demo scenes in linear Transcript mode; `scene_overview*` and
    // real user sessions launch in the new phase-aware `Overview` view.
    s.active_session_mut().view_mode = agentpool_core::settings::ChatViewMode::Transcript;
    // Unfold the edit + test run and its diff so the screenshot shows Rune's native DiffView.
    let scope = s.active_session().view_scope().to_string();
    let views = &mut s.active_session_mut().entry_view_state;
    views.toggle_tool_call(&scope, "activity-tc-diff", false);
    views.toggle_tool_call(&scope, "tc-diff", false);
}

/// The full scene with the exploration group unfolded and the shell command's hover card open.
pub fn scene_shell_hover(s: &mut AppState) {
    scene_full(s);
    let scope = s.active_session().view_scope().to_string();
    let session = s.active_session_mut();
    session
        .entry_view_state
        .toggle_tool_call(&scope, "activity-tc-read-1", false);
    session.shell_hover = Some("tc-scan".into());
}

/// A shell tool call whose command is far wider than the transcript column.
pub fn scene_long_command(s: &mut AppState) {
    scene_full(s);
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    let cmd = "cd crates/agentpool-core && RUST_LOG=debug cargo test --workspace --all-features -- --nocapture --test-threads=1 2>&1 | tee /tmp/agentpool-test-output.log | grep -E 'panicked|FAILED|error\\[' | sort | uniq -c | sort -rn | head -50";
    s.handle_agent_events_for(
        1,
        vec![
            demo_tool(
                &sid,
                "tc-long",
                &format!("`{cmd}`"),
                "execute",
                Some(&serde_json::json!({ "command": cmd }).to_string()),
            ),
            AgentEvent::SessionEvent {
                session_id: sid,
                event: Box::new(AgentEvent::ToolCallUpdate {
                    id: "tc-long".into(),
                    title: FieldPatch::Unchanged,
                    name: None,
                    kind: FieldPatch::Unchanged,
                    status: FieldPatch::Unchanged,
                    blocks: FieldPatch::Set(vec![ToolCallBlock::Text("Command output".into())]),
                    locations: FieldPatch::Unchanged,
                    raw_input: FieldPatch::Unchanged,
                    raw_output: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Unchanged,
                }),
            },
        ],
    );
    let scope = s.active_session().view_scope().to_string();
    s.active_session_mut()
        .entry_view_state
        .toggle_tool_call(&scope, "tc-long", false);
}

/// An Excalidraw drawing as an agent sends it (a ```` ```excalidraw ```` fence in its reply)
/// and the same drawing opened in the file viewer.
pub fn scene_sketch(s: &mut AppState) {
    scene_full(s);
    seed_sketch(s);
}

pub fn scene_sketch_light(s: &mut AppState) {
    scene_full_light(s);
    seed_sketch(s);
}

fn seed_sketch(s: &mut AppState) {
    let flow = "flowchart TD\n  Prompt[User prompt] --> Agent{ACP agent}\n  Agent --> Read[Read files]\n  Agent --> Edit[Edit code]\n  Read --> Reply[Reply]\n  Edit --> Reply";
    let elements = excalidraw_core::core::mermaid::mermaid_elements(flow).unwrap_or_default();
    let drawing = serde_json::json!({
        "type": "excalidraw",
        "version": 2,
        "elements": elements,
        "appState": { "viewBackgroundColor": "#ffffff" },
        "files": {},
    })
    .to_string();
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    s.handle_agent_events_for(
        1,
        vec![
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::UserMessageChunk {
                    message_id: "u-sketch".into(),
                    text: "Sketch how a prompt flows through the agent.".into(),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: sid,
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "m-sketch".into(),
                    text: format!(
                        "Here is the flow, as a drawing you can open in Excalidraw:\n\n```excalidraw\n{drawing}\n```\n\nBoth branches end in the reply."
                    ),
                }),
            },
        ],
    );
    s.file_viewer = Some(crate::state::FileViewerState {
        path: "docs/prompt-flow.excalidraw".into(),
        language: "json",
        content: Some(drawing),
        truncated: false,
        error: None,
        loading: false,
    });
    s.inspector_tab = InspectorTab::FileViewer;
    s.inspector_pane.set_open(true);
}

/// Subagents that run as sessions of their own, with no tool call in the parent
/// (claude-agent-acp): one still running, one that reported back, one that failed.
pub fn scene_subagent_sessions(s: &mut AppState) {
    scene_full(s);
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    let wrap = |event: AgentEvent| AgentEvent::SessionEvent {
        session_id: sid.clone(),
        event: Box::new(event),
    };
    let launch = |sub: &str, title: &str, state: SessionActivity| AgentEvent::SubagentUpdated {
        parent_session_id: sid.clone(),
        session_id: sub.into(),
        title: FieldPatch::Set(title.into()),
        description: FieldPatch::Unchanged,
        state: FieldPatch::Set(state),
        cwd: FieldPatch::Unchanged,
        cancellable: FieldPatch::Set(true),
    };
    let message = |id: &str, from: &str, to: &str, text: &str| AgentEvent::SessionMessagePatch {
        message_id: id.into(),
        sender_session_id: FieldPatch::Set(from.into()),
        recipient_session_id: FieldPatch::Set(to.into()),
        content: FieldPatch::Set(text.into()),
    };
    let events = vec![
        launch(
            "agent_docs",
            "Survey the docs folder",
            SessionActivity::Running,
        ),
        message(
            "m-docs",
            &sid,
            "agent_docs",
            "List every page under docs/ that still mentions gpui-kit, with the line numbers, and say which ones only need a link change.",
        ),
        launch(
            "agent_build",
            "Fix the build",
            SessionActivity::Idle {
                stop_reason: Some("end_turn".into()),
            },
        ),
        message(
            "m-build",
            &sid,
            "agent_build",
            "Make `cargo build` pass again.",
        ),
        message(
            "m-build-reply",
            "agent_build",
            &sid,
            "The build passes again: `rows.rs` was missing an import after the split.",
        ),
        launch(
            "agent_lint",
            "Run clippy",
            SessionActivity::Idle {
                stop_reason: Some("error".into()),
            },
        ),
        message("m-lint", &sid, "agent_lint", "Run clippy on the workspace."),
    ];
    s.handle_agent_events_for(1, events.into_iter().map(wrap).collect());
}

pub fn scene_full(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
}

/// Multi-turn session in the new phase-aware Run Overview view, featuring rising context %,
/// a compaction sawtooth drop, cumulative cost, parallel subagent branch, and changed files.
pub fn scene_overview(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    let wrap = |ev: AgentEvent| AgentEvent::SessionEvent {
        session_id: sid.clone(),
        event: Box::new(ev),
    };
    let turn_specs: &[(&str, &str, u64, f64, u64, bool)] = &[
        (
            "Inspect the workspace state machine",
            "Mapped `WorkspaceDock`, `PaneGroup`, and `TabStrip` interactions across `src/state/workspace.rs`.",
            34_000,
            0.05,
            8_400,
            false,
        ),
        (
            "Add telemetry history to AcpThread",
            "Recorded `UsageSample` points on `UsageUpdated`, `TokenUsage`, and completed compactions.",
            82_000,
            0.12,
            19_200,
            false,
        ),
        (
            "Build per-turn Waterfall & Graph projections",
            "Added `ActivityGraph::from_thread_range` and compressed active-time `TurnWaterfall` lanes.",
            154_000,
            0.23,
            28_600,
            true,
        ),
        (
            "Implement phase-aware Overview UI",
            "Built the synced **Context / Cost / Tokens** line chart aligned 1:1 with the turn activity bars.\n\n### Summary\n- While running, the **Live Run Stage** shows KPIs, Waterfall/Graph execution trace, and the last 4 tool calls.\n- Once the final answer arrives, the **Latest Answer** and clickable **Changed Files** take hero focus, with the trace collapsible above.\n\n```rust\nlet graph = ActivityGraph::from_thread_range(thread, turn.entries.clone());\nlet waterfall = TurnWaterfall::from_graph(&graph);\n```",
            72_000,
            0.34,
            16_900,
            false,
        ),
    ];

    s.handle_agent_events_for(
        1,
        vec![wrap(AgentEvent::UsageUpdated {
            used: FieldPatch::Set(18_000),
            size: FieldPatch::Set(200_000),
            cost: FieldPatch::Set(CostInfo {
                amount: 0.02,
                currency: "USD".into(),
            }),
            cumulative: FieldPatch::Unchanged,
        })],
    );

    for (idx, (prompt, reply, ctx_used, cost, toks, compact)) in turn_specs.iter().enumerate() {
        let mut evs = vec![
            wrap(AgentEvent::UserMessagePatch {
                message_id: format!("ov-u-{idx}"),
                content: FieldPatch::Set((*prompt).into()),
            }),
            wrap(AgentEvent::SessionState(SessionActivity::Running)),
            demo_tool(
                &sid,
                &format!("ov-read-{idx}"),
                "Read `src/ui/overview.rs`",
                "read",
                None,
            ),
            demo_tool(
                &sid,
                &format!("ov-edit-{idx}"),
                "Edit `src/ui/overview.rs`",
                "edit",
                None,
            ),
            wrap(AgentEvent::ToolCallUpdate {
                id: format!("ov-edit-{idx}"),
                title: FieldPatch::Unchanged,
                name: None,
                kind: FieldPatch::Unchanged,
                status: FieldPatch::Set("completed".into()),
                blocks: FieldPatch::Set(vec![ToolCallBlock::Diff {
                    patch: Some("--- a/src/ui/overview.rs\n+++ b/src/ui/overview.rs\n@@ -1,2 +1,3 @@\n pub fn render_overview() {}\n+// synced telemetry + waterfall\n".into()),
                    changed_files: 1,
                }]),
                locations: FieldPatch::Set(vec![ToolCallLocationUi {
                    path: std::path::PathBuf::from("src/ui/overview.rs"),
                    line: Some(1),
                }]),
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            }),
            wrap(AgentEvent::UsageUpdated {
                used: FieldPatch::Set(*ctx_used),
                size: FieldPatch::Set(200_000),
                cost: FieldPatch::Set(CostInfo {
                    amount: *cost,
                    currency: "USD".into(),
                }),
                cumulative: FieldPatch::Unchanged,
            }),
            wrap(AgentEvent::TokenUsage(
                agentpool_core::services::agent::TokenUsageBreakdown {
                    total_tokens: *toks,
                    input_tokens: Some((*toks * 3) / 4),
                    output_tokens: Some(*toks / 4),
                    thought_tokens: None,
                    cached_read_tokens: None,
                    cached_write_tokens: None,
                },
            )),
            wrap(AgentEvent::AgentMessagePatch {
                message_id: format!("ov-a-{idx}"),
                content: FieldPatch::Set((*reply).into()),
            }),
        ];
        if *compact {
            evs.push(wrap(AgentEvent::CompactionUpdate {
                id: format!("ov-cmp-{idx}"),
                status: FieldPatch::Set("completed".into()),
                summary: FieldPatch::Set("Compacted earlier tool output.".into()),
                error: FieldPatch::Unchanged,
            }));
        }
        evs.push(wrap(AgentEvent::SessionState(SessionActivity::Idle {
            stop_reason: Some("end_turn".into()),
        })));
        s.handle_agent_events_for(1, evs);
    }

    let sess = s.active_session_mut();
    sess.view_mode = agentpool_core::settings::ChatViewMode::Overview;
    sess.overview_trace_expanded = true;
}

pub fn scene_overview_light(s: &mut AppState) {
    scene_overview(s);
    s.settings_store.settings_mut().theme = ThemePreference::Light;
}

/// Live running phase of the Overview view: agent executing tools before the final answer lands.
pub fn scene_overview_running(s: &mut AppState) {
    scene_overview(s);
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    let wrap = |ev: AgentEvent| AgentEvent::SessionEvent {
        session_id: sid.clone(),
        event: Box::new(ev),
    };
    s.handle_agent_events_for(
        1,
        vec![
            wrap(AgentEvent::UserMessagePatch {
                message_id: "ov-live-u".into(),
                content: FieldPatch::Set(
                    "Run full workspace clippy & visual snapshot sweep".into(),
                ),
            }),
            wrap(AgentEvent::SessionState(SessionActivity::Running)),
            demo_tool(
                &sid,
                "ov-live-tc-1",
                "Read `src/ui/overview.rs`",
                "read",
                None,
            ),
            wrap(AgentEvent::ToolCallUpdate {
                id: "ov-live-tc-2".into(),
                title: FieldPatch::Set("Run `cargo test --workspace`".into()),
                name: None,
                kind: FieldPatch::Set("execute".into()),
                status: FieldPatch::Set("in_progress".into()),
                blocks: FieldPatch::Unchanged,
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            }),
        ],
    );
    s.active_session_mut().view_mode = agentpool_core::settings::ChatViewMode::Overview;
    s.active_session_mut().overview_selected_turn = None;
}

pub fn scene_quota(s: &mut AppState) {
    scene_full(s);
    s.active_connection_mut().capabilities.can_quota = true;
    s.active_connection_mut().quota = Some(vec![QuotaPoolUi {
        id: "claude".into(),
        label: Some("Claude plan".into()),
        description: None,
        state: Some(QuotaPoolStateUi::Available),
        meters: vec![
            QuotaMeterUi {
                id: "five-hour".into(),
                label: Some("5h limit".into()),
                used_percent: Some(42.0),
                used: None,
                limit: None,
                remaining: None,
                unit: None,
                window: Some("PT5H".into()),
                resets_at: Some("2026-12-19T18:00:00Z".into()),
                status: None,
            },
            QuotaMeterUi {
                id: "weekly".into(),
                label: Some("Weekly".into()),
                used_percent: Some(87.0),
                used: None,
                limit: None,
                remaining: None,
                unit: None,
                window: Some("P7D".into()),
                resets_at: Some("2026-12-23T12:00:00Z".into()),
                status: None,
            },
        ],
    }]);
    s.connections[1].capabilities.can_quota = true;
    s.connections[1].quota = Some(vec![QuotaPoolUi {
        id: "opencode".into(),
        label: Some("OpenCode plan".into()),
        description: None,
        state: Some(QuotaPoolStateUi::Available),
        meters: vec![QuotaMeterUi {
            id: "monthly".into(),
            label: Some("Monthly".into()),
            used_percent: Some(25.0),
            used: None,
            limit: None,
            remaining: None,
            unit: None,
            window: Some("P1M".into()),
            resets_at: None,
            status: None,
        }],
    }]);
}

pub fn scene_full_light(s: &mut AppState) {
    seed_rich_connected_workspace(s, false);
}

pub fn scene_overlays(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    let sid = "sess-arch".to_string();
    s.handle_agent_events_for(
        1,
        vec![
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::PermissionRequested(PendingPermission {
                    request_id: 42,
                    title: "Clean up stale snapshots and re-run clippy".into(),
                    description: Some("Verify workspace builds with zero warnings".into()),
                    tool_call_id: None,
                    command: Some(agentpool_core::services::agent::PermissionCommand {
                        command: "find target/ui-snapshots -name '*.png' -mtime +7 -delete && cargo clippy --workspace --all-targets 2>&1 | tee clippy.log | grep -c warning".into(),
                        cwd: Some("/workspace/agentpool-rs".into()),
                    }),
                    options: vec![
                        PermissionOptionUi {
                            option_id: "allow-once".into(),
                            name: "Allow once".into(),
                            is_allow: true,
                            allows_once: true,
                            refuses_once: false,
                        },
                        PermissionOptionUi {
                            option_id: "allow-always".into(),
                            name: "Always allow".into(),
                            is_allow: true,
                            allows_once: false,
                            refuses_once: false,
                        },
                        PermissionOptionUi {
                            option_id: "reject".into(),
                            name: "Reject".into(),
                            is_allow: false,
                            allows_once: false,
                            refuses_once: true,
                        },
                    ],
                })),
            },
            AgentEvent::SessionEvent {
                session_id: sid,
                event: Box::new(AgentEvent::ElicitationRequested(PendingElicitation {
                    request_id: 7,
                    message: "Configure release target for the Rune build".into(),
                    mode: ElicitationModeUi::Form {
                        title: Some("Build Target".into()),
                        description: Some("Select primary platform and optional features.".into()),
                        fields: vec![
                            ElicitationField {
                                name: "target".into(),
                                label: "Target platform".into(),
                                description: Some("Choose the primary build target".into()),
                                required: true,
                                kind: ElicitationFieldKind::SingleSelect {
                                    options: vec![
                                        ElicitationChoice {
                                            value: "linux-x64".into(),
                                            label: "Linux x86_64".into(),
                                            description: None,
                                        },
                                        ElicitationChoice {
                                            value: "macos-arm64".into(),
                                            label: "macOS Apple Silicon".into(),
                                            description: None,
                                        },
                                    ],
                                    default: Some("linux-x64".into()),
                                },
                            },
                            ElicitationField {
                                name: "enable_mermaid".into(),
                                label: "Bundle native Mermaid".into(),
                                description: None,
                                required: false,
                                kind: ElicitationFieldKind::Boolean {
                                    default: Some(true),
                                },
                            },
                        ],
                    },
                })),
            },
        ],
    );
    s.active_session_mut().message_queue.enqueue(
        "Also run the headless snapshot script".into(),
        Vec::new(),
        Vec::new(),
    );
}

/// The full scene with the plan pill above the composer opened to its checklist.
pub fn scene_plan_open(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.active_session_mut().plan_expanded = true;
}

pub fn scene_subagent(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.inspect_subagent(Some("sub-audit".into()));
}

pub fn scene_activity(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    let sid = "sess-arch".to_string();
    // Add a second concurrent, actively running subagent + tool call steps so the
    // git-graph timeline showcases both a completed/merged branch and a live branch!
    s.handle_agent_events_for(
        1,
        vec![
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::SubagentEvent {
                    session_id: "sub-audit".into(),
                    event: Box::new(AgentEvent::ToolCallUpdate {
                        id: "tc-sub-read".into(),
                        title: FieldPatch::Set("Inspect rune-kit exports".into()),
                        name: None,
                        kind: FieldPatch::Set("read".into()),
                        status: FieldPatch::Set("completed".into()),
                        blocks: FieldPatch::Unchanged,
                        locations: FieldPatch::Set(vec![ToolCallLocationUi {
                            path: PathBuf::from("crates/rune-kit/src/lib.rs"),
                            line: Some(1),
                        }]),
                        raw_input: FieldPatch::Unchanged,
                        raw_output: FieldPatch::Unchanged,
                        cancellable: FieldPatch::Unchanged,
                    }),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::SubagentUpdated {
                    parent_session_id: sid.clone(),
                    session_id: "sub-bench".into(),
                    title: FieldPatch::Set("Benchmark GPU frames".into()),
                    description: FieldPatch::Set("Measure headless snap frame times".into()),
                    state: FieldPatch::Set(SessionActivity::Running),
                    cwd: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(true),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::ToolCallUpdate {
                    id: "tc-spawn-bench".into(),
                    title: FieldPatch::Set("Benchmark GPU frames".into()),
                    name: None,
                    kind: FieldPatch::Set("subagent".into()),
                    status: FieldPatch::Set("running".into()),
                    blocks: FieldPatch::Set(vec![ToolCallBlock::SubagentSession {
                        session_id: "sub-bench".into(),
                    }]),
                    locations: FieldPatch::Unchanged,
                    raw_input: FieldPatch::Unchanged,
                    raw_output: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(true),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::SubagentEvent {
                    session_id: "sub-bench".into(),
                    event: Box::new(AgentEvent::ToolCallUpdate {
                        id: "tc-bench-run".into(),
                        title: FieldPatch::Set("cargo run -- --snap bench.png".into()),
                        name: None,
                        kind: FieldPatch::Set("execute".into()),
                        status: FieldPatch::Set("running".into()),
                        blocks: FieldPatch::Unchanged,
                        locations: FieldPatch::Unchanged,
                        raw_input: FieldPatch::Unchanged,
                        raw_output: FieldPatch::Unchanged,
                        cancellable: FieldPatch::Set(true),
                    }),
                }),
            },
        ],
    );
    s.inspector_tab = InspectorTab::Activity;
    s.inspector_pane.set_open(true);
}

pub fn scene_palette(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.palette_query = TextEdit::new("");
    s.active_modal = Some(ActiveModal::CommandPalette);
}

/// A form with every kind of field, from the JSON Schema of a program.
pub fn scene_form(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    let schema = json!({
        "type": "object",
        "required": ["task", "effort", "reviewers", "servers"],
        "properties": {
            "task": {
                "type": "string", "title": "Task", "minLength": 1,
                "description": "What the builder has to do. It sees nothing else of this conversation.",
            },
            "contact": { "type": "string", "title": "Contact", "format": "email" },
            "rounds": {
                "type": "integer", "title": "Rounds", "minimum": 1, "maximum": 5, "default": 2,
            },
            "budget": {
                "type": "number", "title": "Budget", "description": "In dollars.", "minimum": 0,
            },
            "worktree": {
                "type": "boolean", "title": "Own worktree", "default": true,
                "description": "Leaves your working copy alone.",
            },
            "effort": {
                "title": "Effort", "default": "high",
                "oneOf": [
                    { "const": "low", "title": "Low" },
                    { "const": "high", "title": "High", "description": "slower, finds more" },
                ],
            },
            "reviewers": {
                "type": "array", "title": "Reviewers", "minItems": 1, "maxItems": 2,
                "items": { "enum": ["codex", "claude", "gemini"] }, "default": ["gemini"],
            },
            "limits": {
                "type": "object", "title": "Limits", "required": ["minutes"],
                "properties": {
                    "minutes": { "type": "integer", "title": "Minutes", "default": 30 },
                    "until": { "type": "string", "title": "Until", "format": "date-time" },
                },
            },
            "paths": {
                "type": "array", "title": "Paths", "items": { "type": "string" },
                "default": ["crates/schema-form"],
            },
            "servers": {
                "type": "array", "title": "MCP servers", "maxItems": 3,
                "items": {
                    "type": "object", "title": "Server", "required": ["name", "url"],
                    "properties": {
                        "name": { "type": "string", "title": "Name" },
                        "url": { "type": "string", "title": "Address", "format": "uri" },
                    },
                },
                "default": [{ "name": "browser" }],
            },
            "pick": {
                "title": "Pick", "description": "A rule for the model.",
                "anyOf": [{ "type": "string" }, { "type": "object" }],
                "default": { "best": "coding_agent" },
            },
        },
    });
    s.form_modal = Some(FormModalState {
        title: "Start build-review".into(),
        form: Form::new(&schema),
    });
    s.active_modal = Some(ActiveModal::Form);
}

/// The same after a submit that failed.
pub fn scene_form_problems(s: &mut AppState) {
    scene_form(s);
    s.submit_form_modal();
}

pub fn scene_agent_picker(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.active_modal = Some(ActiveModal::AgentPicker);
}

pub fn scene_agents(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.agent_profiles.set_disabled("remote-opencode", true);
    s.active_modal = Some(ActiveModal::AgentsManager);
}

/// The agents dialog editing a saved profile (a remote one when there is one).
pub fn scene_agents_edit(s: &mut AppState) {
    scene_agents(s);
    let profiles = s.agent_profiles.profiles();
    let id = profiles
        .iter()
        .find(|p| matches!(p.source, AgentSource::Remote { .. }))
        .or(profiles.first())
        .map(|p| p.id.clone());
    if let Some(id) = id {
        s.open_agent_profile_editor(&id);
    }
}

/// The agents dialog's tab about the shared `agentpool-mcp serve`.
pub fn scene_shared_server(s: &mut AppState) {
    scene_agents(s);
    let prompt = |agent: &str, client: &str, seconds: u64, prompt: &str| RunningPrompt {
        agent: agent.into(),
        session: Some(format!("019b6f2c-{seconds:04}")),
        client: Some(client.into()),
        cwd: "/home/me/projects/agentpool-rs".into(),
        seconds,
        waits_for_answer: false,
        prompt: prompt.into(),
        script: None,
    };
    let mut waiting = prompt(
        "claude-acp",
        "codex",
        94,
        "Find out why the build fails on Windows and fix it",
    );
    waiting.waits_for_answer = true;
    let mut starting = prompt(
        "remote-opencode",
        "claude-code",
        2,
        "Compare the two parsers",
    );
    starting.session = None;
    starting.script = Some("script-5b1f09c2".into());
    let now = Local::now();
    let script = |id: &str, state, minutes: i64, code: &str| Script {
        id: format!("script-{id}"),
        state,
        client: Some("claude-code".into()),
        cwd: Some("/home/me/projects/agentpool-rs".into()),
        since: now - TimeDelta::minutes(minutes),
        ended: (state != ScriptState::Running).then(|| now - TimeDelta::minutes(minutes / 2)),
        code: code.into(),
        waits_for: Vec::new(),
        open_questions: Vec::new(),
        last_log: None,
        error: None,
    };
    let mut review = script(
        "5b1f09c2",
        ScriptState::Running,
        7,
        "const schema = { type: \"object\", properties: { ok: { type: \"boolean\" }, problems: { type: \"string\" } } } let work = await…",
    );
    review.waits_for = vec![
        "answer of remote-opencode".into(),
        "event turn_ended".into(),
    ];
    review.last_log = Some("round 2 {\"ok\":false,\"problems\":\"a race in the queue\"}".into());
    let mut asks = script(
        "c07ae414",
        ScriptState::Running,
        2,
        "return (await ask({ agent: \"codex\", prompt: \"Fix the failing tests.\" })).text",
    );
    asks.waits_for = vec!["answer of codex".into()];
    asks.open_questions = vec!["Codex asks: Run `cargo test --workspace`?".into()];
    let mut failed = script(
        "91d3e6f0",
        ScriptState::Failed,
        50,
        "const both = await Promise.all([\"codex\", \"claude\"].map(agent => ask({ agent, prompt })))",
    );
    failed.error = Some("Error: out of quota\n    at <program>:4:22".into());
    let done = script(
        "2fe8aa01",
        ScriptState::Finished,
        300,
        "return await event(\"ci_done\")",
    );
    let agent = |id: &str, idle_seconds| RunningAgent {
        id: id.into(),
        idle_seconds,
    };
    s.agents_modal.tab = AgentsTab::SharedServer;
    s.agents_modal.shared_server.view = SharedServerView::Running(Overview {
        prompts: vec![
            prompt(
                "claude-acp",
                "claude-code",
                312,
                "Review the last commit. Look for races between ending an agent and a new request, and for…",
            ),
            waiting,
            starting,
        ],
        agents: vec![
            agent("claude-acp", None),
            agent("gemini", Some(245)),
            agent("remote-opencode", None),
        ],
        scripts: vec![done, failed, review, asks],
    });
}

/// The same without a server.
pub fn scene_shared_server_none(s: &mut AppState) {
    scene_agents(s);
    s.agents_modal.tab = AgentsTab::SharedServer;
    s.agents_modal.shared_server.view = SharedServerView::None(Some("agentpool-mcp".into()));
}

fn seed_shared_sessions(s: &mut AppState, dark: bool) {
    seed_rich_connected_workspace(s, dark);
    let session = |agent: (&str, &str), id: &str, title: &str, minutes: i64, state| SharedSession {
        agent: agent.0.into(),
        agent_name: agent.1.into(),
        session: id.into(),
        cwd: "/workspace/agentpool-rs".into(),
        title: title.into(),
        updated_at: chrono::Utc::now() - TimeDelta::minutes(minutes),
        client: Some("claude-code".into()),
        script: None,
        state,
    };
    let (codex, gemini) = (("codex", "Codex"), ("gemini", "Gemini"));
    let mut asked_by_codex = session(
        ("claude-acp", "Claude Code"),
        "s3",
        "Is the new cache safe with two writers?",
        12,
        SharedState::Idle,
    );
    asked_by_codex.client = Some("codex".into());
    let mut of_script = session(
        gemini,
        "s4",
        "Summarize the open issues",
        95,
        SharedState::Idle,
    );
    of_script.script = Some("script-5b1f09c2".into());
    let mut sessions = vec![
        session(
            codex,
            "s1",
            "Fix the failing Windows build",
            0,
            SharedState::Waiting,
        ),
        session(
            gemini,
            "s2",
            "Review the last commit. Look for races",
            1,
            SharedState::Running,
        ),
        asked_by_codex,
        of_script,
    ];
    sessions.extend((5..10).map(|n| {
        let title = format!("Check step {n} of the plan");
        session(codex, &format!("s{n}"), &title, 60 * n, SharedState::Idle)
    }));
    s.shared_sessions_seen(sessions);
}

/// The sidebar with sessions of the shared server, none of them open.
pub fn scene_shared_sessions_list(s: &mut AppState) {
    seed_shared_sessions(s, true);
}

pub fn scene_shared_sessions_light(s: &mut AppState) {
    seed_waiting_shared_session(s, false);
}

/// A session of the shared server that waits for an answer.
pub fn scene_shared_sessions(s: &mut AppState) {
    seed_waiting_shared_session(s, true);
}

fn seed_waiting_shared_session(s: &mut AppState, dark: bool) {
    seed_shared_sessions(s, dark);
    s.open_shared_session("codex", "s1", crate::state::Place::Here);
    let in_session = |event| AgentEvent::SessionEvent {
        session_id: "s1".into(),
        event: Box::new(event),
    };
    let events =
        vec![
        AgentEvent::Initialized {
            agent_name: "codex-acp".into(),
            agent_version: Some("0.31.0".into()),
            auth_methods: Vec::new(),
            capabilities: SessionCapabilitiesInfo::default(),
        },
        in_session(AgentEvent::UserMessagePatch {
            message_id: "u".into(),
            content: FieldPatch::Set(
                "The build fails on Windows since the last commit. Find out why and fix it.".into(),
            ),
        }),
        in_session(AgentEvent::SessionState(SessionActivity::Running)),
        in_session(AgentEvent::AgentMessagePatch {
            message_id: "a".into(),
            content: FieldPatch::Set(
                "`worktree.rs` compares paths as text, and Windows returns them with `\\\\?\\` in \
                 front. I compare the canonical paths instead, and run the tests now."
                    .into(),
            ),
        }),
        demo_tool(
            "s1",
            "edit",
            "Edit crates/agentpool-mcp/src/worktree.rs",
            "edit",
            None,
        ),
        in_session(AgentEvent::PermissionRequested(PendingPermission {
            request_id: 1,
            title: "Run cargo test -p agentpool-mcp worktree?".into(),
            description: None,
            options: [("yes", "Allow once"), ("always", "Always allow"), ("no", "Reject")]
                .map(|(id, name)| PermissionOptionUi {
                    option_id: id.into(),
                    name: name.into(),
                    is_allow: id != "no",
                    allows_once: id == "yes",
                    refuses_once: id == "no",
                })
                .into(),
            tool_call_id: None,
            command: Some(PermissionCommand {
                command: "cargo test -p agentpool-mcp worktree".into(),
                cwd: Some("/workspace/agentpool-rs".into()),
            }),
        })),
    ];
    let conn_id = s.active_connection_id;
    s.handle_agent_events_for(conn_id, events);
    s.active_session_mut().view_mode = agentpool_core::settings::ChatViewMode::Transcript;
}

/// The agents dialog's tab about the user's hooks.
pub fn scene_hooks(s: &mut AppState) {
    scene_agents(s);
    let hook = |written: serde_json::Value, problem: Option<&str>, runs: &[(u64, &str, bool)]| {
        let runs = runs.iter().map(|(seconds, outcome, went_wrong)| Run {
            at: SystemTime::now() - Duration::from_secs(*seconds),
            agent: Some("claude-acp".into()),
            session: Some("sess-arch".into()),
            outcome: (*outcome).into(),
            went_wrong: *went_wrong,
        });
        HookView {
            place: HookPlace {
                id: written["id"].as_str().unwrap_or_default().into(),
                nth: 0,
            },
            problem: problem.map(Into::into),
            runs: runs.collect(),
            written,
        }
    };
    s.agents_modal.tab = AgentsTab::Hooks;
    s.agents_modal.hooks.view = HooksView::Hooks(vec![
        hook(
            json!({
                "id": "no-force-push",
                "when": ".message.method == \"session/request_permission\" and (.tool.rawInput | tostring | test(\"push.*--force\"))",
                "run": "echo 'No force pushes.' >&2; exit 2",
                "wait": true,
                "timeout": 5,
            }),
            None,
            &[
                (42, "denied it", false),
                (4000, "was killed after 5s", true),
            ],
        ),
        hook(
            json!({
                "id": "short",
                "when": ".message.method == \"session/prompt\"",
                "set": ".message | .params.prompt += [{type: \"text\", text: \"Answer in at most five sentences.\"}]",
            }),
            None,
            &[],
        ),
        hook(
            json!({ "id": "format", "when": ".tool.kind = = \"edit\"", "run": "cargo fmt" }),
            Some("`when` is not a jq filter: unexpected `=`"),
            &[],
        ),
        hook(
            json!({
                "id": "done",
                "when": ".text",
                "run": "jq -j '.agent.name, \"\\u0000\", .text[:200]' | xargs -0 notify-send",
                "disabled": true,
            }),
            None,
            &[],
        ),
    ]);
}

/// The same without any.
pub fn scene_hooks_none(s: &mut AppState) {
    scene_agents(s);
    s.agents_modal.tab = AgentsTab::Hooks;
    s.agents_modal.hooks.view = HooksView::Hooks(Vec::new());
}

pub fn scene_setup(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.active_modal = Some(ActiveModal::SessionSetup);
}

/// A long session: `turns` prompt/answer/tool-call turns (5 entries each), for measuring how
/// the transcript scales.
pub fn seed_long_session(s: &mut AppState, turns: usize) {
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    let mut events = Vec::with_capacity(turns * 5);
    for t in 0..turns {
        let session = s.active_session_mut();
        session.thread.push_user_message(
            format!("Turn {t}: look at module {t} and tighten its error handling."),
            Vec::new(),
        );
        for (i, (kind, title)) in [
            ("read", format!("Read src/module_{t}.rs")),
            ("search", format!("grep \"unwrap()\" src/module_{t}.rs")),
            (
                "execute",
                format!("`cargo test -p module_{t} 2>&1 | tail -20`"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            events.push(demo_tool(&sid, &format!("tc-{t}-{i}"), &title, kind, None));
        }
        events.push(AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: format!("m-{t}"),
                text: format!(
                    "Module {t} now returns `Result` instead of panicking.\n\n\
                     - replaced 3 `unwrap()` calls\n- added a test for the empty input\n\n\
                     ```rust\nfn parse(input: &str) -> Result<Config, Error> {{\n    \
                     let raw = input.trim();\n    if raw.is_empty() {{ return Err(Error::Empty); }}\n    \
                     toml::from_str(raw).map_err(Error::Toml)\n}}\n```"
                ),
            }),
        });
        // Apply per turn so user messages and agent events interleave in order.
        s.handle_agent_events_for(1, std::mem::take(&mut events));
    }
}

/// The full scene plus 1,000 more turns (about 5,000 entries).
pub fn scene_long_session(s: &mut AppState) {
    scene_full(s);
    seed_long_session(s, 1000);
}

/// A session of `turns` turns of different kinds, for the turn strip: questions answered
/// without tools, explorations, edits (some with failed commands), subagents and the odd error.
pub fn seed_strip_session(s: &mut AppState, turns: usize) {
    const PROMPTS: &[&str] = &[
        "Why does the transcript jump when a tool call finishes?",
        "Add a hover card to the turn strip showing what each turn changed",
        "Look through the worker for places that block the UI thread",
        "Rename `ThreadEntry::Notice` to `Banner` everywhere\nand update the docs and tests too",
        "Run clippy and fix whatever it finds",
        "What does `OutlineCache::update` cost on a 5000-entry session?",
        "Split `state.rs` into smaller modules, one per concern",
        "The build fails on CI with a linker error, can you check?",
        "Explain how MCP-over-ACP routes a tool call back to us",
        "Have a subagent audit the keyring code while you fix the settings dialog",
    ];
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    for t in 0..turns {
        // A cheap deterministic shuffle so neighbouring turns differ.
        let r = (t.wrapping_mul(2_654_435_761) >> 7) % 100;
        let prompt = PROMPTS[(t * 7 + r) % PROMPTS.len()];
        s.active_session_mut()
            .thread
            .push_user_message(prompt.to_string(), Vec::new());
        let tool = |id: String, title: String, kind: &str, status: &str, path: Option<String>| {
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::ToolCallUpdate {
                    id,
                    title: FieldPatch::Set(title),
                    name: None,
                    kind: FieldPatch::Set(kind.into()),
                    status: FieldPatch::Set(status.into()),
                    blocks: FieldPatch::Unchanged,
                    locations: path.map_or(FieldPatch::Unchanged, |p| {
                        FieldPatch::Set(vec![ToolCallLocationUi {
                            path: PathBuf::from("/workspace/agentpool-rs").join(p),
                            line: None,
                        }])
                    }),
                    raw_input: FieldPatch::Unchanged,
                    raw_output: FieldPatch::Unchanged,
                    cancellable: FieldPatch::Set(false),
                }),
            }
        };
        let mut events = Vec::new();
        let reads = 1 + r % 6;
        match r {
            // Plain questions and answers.
            0..=24 => {}
            // Exploration.
            25..=49 => {
                for i in 0..reads * 2 {
                    events.push(tool(
                        format!("v-{t}-r{i}"),
                        format!("Read src/ui/module_{i}.rs"),
                        if i % 3 == 2 { "search" } else { "read" },
                        "completed",
                        None,
                    ));
                }
            }
            // Edits, some with a failing command.
            50..=84 => {
                for i in 0..reads {
                    events.push(tool(
                        format!("v-{t}-r{i}"),
                        format!("Read src/ui/module_{i}.rs"),
                        "read",
                        "completed",
                        None,
                    ));
                }
                for i in 0..1 + r % 7 {
                    let file = format!(
                        "src/ui/{}.rs",
                        [
                            "timeline",
                            "composer",
                            "state",
                            "turn_strip",
                            "sidebar",
                            "overlays",
                            "status_bar"
                        ][(i + t) % 7]
                    );
                    events.push(tool(
                        format!("v-{t}-e{i}"),
                        format!("Edit {file}"),
                        "edit",
                        "completed",
                        Some(file),
                    ));
                }
                events.push(tool(
                    format!("v-{t}-x"),
                    "`cargo test --workspace`".into(),
                    "execute",
                    if r % 4 == 0 { "failed" } else { "completed" },
                    None,
                ));
                if r % 9 == 0 {
                    events.push(tool(
                        format!("v-{t}-d"),
                        "Delete src/ui/old_panel.rs".into(),
                        "delete",
                        "completed",
                        Some("src/ui/old_panel.rs".into()),
                    ));
                }
            }
            // Subagents.
            85..=94 => {
                events.push(tool(
                    format!("v-{t}-s"),
                    "Audit the keyring code".into(),
                    "subagent",
                    "completed",
                    None,
                ));
            }
            // A command that fails and a turn that ends in an error.
            _ => {
                events.push(tool(
                    format!("v-{t}-x"),
                    "`cargo build --release`".into(),
                    "execute",
                    "failed",
                    None,
                ));
            }
        }
        events.push(AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: format!("v-m-{t}"),
                text: "Done: the change is in and the tests pass.\n\n"
                    .repeat(1 + (r % 13) * (r % 5)),
            }),
        });
        s.handle_agent_events_for(1, events);
        if r >= 95 {
            s.active_session_mut()
                .thread
                .push_error("Agent stopped: the model's context window is full");
        }
    }
    s.handle_agent_events_for(
        1,
        vec![AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::SessionState(SessionActivity::Idle {
                stop_reason: Some("end_turn".into()),
            })),
        }],
    );
}

/// The full scene plus a dozen turns of every kind: the turn strip under the composer.
pub fn scene_strip(s: &mut AppState) {
    scene_full(s);
    seed_strip_session(s, 12);
}

pub fn scene_strip_light(s: &mut AppState) {
    scene_full_light(s);
    seed_strip_session(s, 12);
}

/// The turn strip with its hover card open on a turn that edited files.
pub fn scene_strip_hover(s: &mut AppState) {
    scene_strip(s);
    hover_strip_on_an_edit(s);
}

pub fn scene_strip_hover_light(s: &mut AppState) {
    scene_strip_light(s);
    hover_strip_on_an_edit(s);
}

fn hover_strip_on_an_edit(s: &mut AppState) {
    let session = s.active_session_mut();
    let turns = session.turn_outline();
    session.strip_hover = turns
        .iter()
        .rposition(|t| t.files_changed.len() > 2 && t.counts.failed > 0)
        .or_else(|| turns.iter().rposition(|t| !t.files_changed.is_empty()));
}

/// The strip while the last turn is still running.
pub fn scene_strip_running(s: &mut AppState) {
    scene_strip(s);
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    s.active_session_mut()
        .thread
        .push_user_message("Now make the strip scrub smoothly".to_string(), Vec::new());
    s.handle_agent_events_for(
        1,
        vec![
            AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::SessionState(SessionActivity::Running)),
            },
            demo_tool(&sid, "run-read", "Read src/ui/turn_strip.rs", "read", None),
        ],
    );
}

/// 1,000 varied turns: the strip in buckets.
pub fn scene_strip_long(s: &mut AppState) {
    scene_full(s);
    seed_strip_session(s, 1000);
}

pub fn scene_strip_long_hover(s: &mut AppState) {
    scene_strip_long(s);
    hover_strip_on_an_edit(s);
}

/// A tool call with a status, an optional location and an optional diff, for demo transcripts.
#[cfg(test)]
fn rail_tool(
    sid: &str,
    id: &str,
    title: &str,
    kind: &str,
    status: &str,
    path: Option<&str>,
    patch: Option<String>,
) -> AgentEvent {
    AgentEvent::SessionEvent {
        session_id: sid.to_string(),
        event: Box::new(AgentEvent::ToolCallUpdate {
            id: id.into(),
            title: FieldPatch::Set(title.into()),
            name: None,
            kind: FieldPatch::Set(kind.into()),
            status: FieldPatch::Set(status.into()),
            blocks: match patch {
                Some(p) => FieldPatch::Set(vec![ToolCallBlock::Diff {
                    patch: Some(p),
                    changed_files: 1,
                }]),
                None => FieldPatch::Unchanged,
            },
            locations: match path {
                Some(p) => FieldPatch::Set(vec![ToolCallLocationUi {
                    path: p.into(),
                    line: None,
                }]),
                None => FieldPatch::Unchanged,
            },
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        }),
    }
}

/// `turns` more turns of many kinds, for the turn rail: plain answers, exploring, edits, failing
/// test runs, deletions, subagents, errors and turns that touch many files.
#[cfg(test)]
pub fn seed_varied_session(s: &mut AppState, turns: usize) {
    let sid = s
        .active_session()
        .thread
        .session_id()
        .unwrap_or_default()
        .to_string();
    let reply = |t: usize, text: String| AgentEvent::SessionEvent {
        session_id: sid.clone(),
        event: Box::new(AgentEvent::AgentMessageChunk {
            message_id: format!("rail-m-{t}"),
            text,
        }),
    };
    let patch = |file: &str| {
        Some(format!(
            "--- a/{file}\n+++ b/{file}\n@@ -1,3 +1,3 @@\n fn parse(input: &str) {{\n-    input.parse().unwrap()\n+    input.parse()?\n }}\n"
        ))
    };
    const MODULES: [&str; 7] = [
        "parser", "config", "session", "rail", "outline", "keys", "theme",
    ];
    for t in 0..turns {
        let m = MODULES[t % MODULES.len()];
        let file = format!("src/{m}.rs");
        let kind = (t * 4 + t / 9) % 9;
        let prompt = match kind {
            0 => format!("What does `{m}::load` return when the file is missing?"),
            1 => format!("Find every caller of `{m}::open` and tell me which ones ignore errors."),
            2 => format!("Make `{m}::parse` return a Result instead of panicking."),
            3 => format!(
                "Fix the failing {m} tests.\nThey broke after the last refactor; keep the public API."
            ),
            4 => format!("Explain how {m} fits into the rest of the app, in some detail."),
            5 => format!("Remove the old {m}_legacy module, nothing uses it anymore."),
            6 => format!("Ask a subagent to review the {m} docs while you keep going."),
            7 => format!("Benchmark {m} against main."),
            _ => format!(
                "Rename `{m}::Handle` to `{m}::Session` everywhere.\nUpdate docs and tests too.\nKeep the old name as a deprecated alias for one release."
            ),
        };
        s.active_session_mut()
            .thread
            .push_user_message(prompt, Vec::new());
        let id = |i: usize| format!("rail-tc-{t}-{i}");
        let read = |i: usize, f: &str| {
            rail_tool(
                &sid,
                &id(i),
                &format!("Read {f}"),
                "read",
                "completed",
                Some(f),
                None,
            )
        };
        let edit = |i: usize, f: &str| {
            let title = format!("Edit {f}");
            rail_tool(&sid, &id(i), &title, "edit", "completed", Some(f), patch(f))
        };
        let search = |i: usize, q: &str| {
            let title = format!("grep \"{q}\" src");
            rail_tool(&sid, &id(i), &title, "search", "completed", None, None)
        };
        let run = |i: usize, cmd: &str, ok: bool| {
            let status = if ok { "completed" } else { "failed" };
            rail_tool(
                &sid,
                &id(i),
                &format!("`{cmd}`"),
                "execute",
                status,
                None,
                None,
            )
        };
        let test = format!("cargo test {m}");
        let events: Vec<AgentEvent> = match kind {
            0 => vec![reply(
                t,
                format!("`{m}::load` returns `Ok(Default::default())` when the file is missing."),
            )],
            1 => vec![
                read(0, "src/main.rs"),
                read(1, "src/state.rs"),
                read(2, &file),
                search(3, &format!("{m}::open")),
                reply(
                    t,
                    "Two callers drop the error: `state.rs:412` and `main.rs:88`.".into(),
                ),
            ],
            2 => vec![
                read(0, &file),
                edit(1, &file),
                run(2, &test, true),
                reply(
                    t,
                    format!("`{m}::parse` returns `Result<_, ParseError>` now."),
                ),
            ],
            3 => vec![
                run(0, &test, false),
                edit(1, &file),
                edit(2, &format!("tests/{m}_tests.rs")),
                run(3, &test, false),
                run(4, &format!("{test} -- --nocapture"), true),
                reply(
                    t,
                    "Fixed: the tests compared against the old error type.".into(),
                ),
            ],
            4 => {
                let paragraph = "It sits between the transport and the views: events come in, \
                    get folded into the thread, and the views read the thread. Nothing in it \
                    knows about the UI toolkit.\n\n";
                vec![reply(
                    t,
                    format!("## How {m} fits in\n\n{}", paragraph.repeat(6)),
                )]
            }
            5 => {
                let old = format!("src/{m}_legacy.rs");
                vec![
                    search(0, &format!("{m}_legacy")),
                    rail_tool(
                        &sid,
                        &id(1),
                        &format!("Delete {old}"),
                        "delete",
                        "completed",
                        Some(&old),
                        None,
                    ),
                    edit(2, "src/lib.rs"),
                    reply(t, format!("Removed `{m}_legacy` and its `mod` line.")),
                ]
            }
            6 => {
                let sub = format!("agent_{m}_{t}");
                let wrap = |event: AgentEvent| AgentEvent::SessionEvent {
                    session_id: sid.clone(),
                    event: Box::new(event),
                };
                vec![
                    wrap(AgentEvent::SubagentUpdated {
                        parent_session_id: sid.clone(),
                        session_id: sub.clone(),
                        title: FieldPatch::Set(format!("Review the {m} docs")),
                        description: FieldPatch::Unchanged,
                        state: FieldPatch::Set(SessionActivity::Idle {
                            stop_reason: Some("end_turn".into()),
                        }),
                        cwd: FieldPatch::Unchanged,
                        cancellable: FieldPatch::Set(false),
                    }),
                    wrap(AgentEvent::SessionMessagePatch {
                        message_id: format!("rail-task-{t}"),
                        sender_session_id: FieldPatch::Set(sid.clone()),
                        recipient_session_id: FieldPatch::Set(sub),
                        content: FieldPatch::Set(format!(
                            "List what is out of date in docs/{m}.md."
                        )),
                    }),
                    reply(t, "A subagent is reviewing the docs.".into()),
                ]
            }
            7 => {
                let mut events = vec![run(0, &format!("cargo bench -p {m}"), true)];
                if (t / 9) % 8 != 0 {
                    events.push(reply(
                        t,
                        format!("{m} is 4% faster than on main, within noise."),
                    ));
                }
                events
            }
            _ => {
                let files = [
                    "src/lib.rs",
                    "src/state.rs",
                    "src/ui/mod.rs",
                    "src/ui/timeline.rs",
                    "docs/guide.md",
                    "tests/api.rs",
                    &file,
                ];
                let mut events: Vec<AgentEvent> =
                    files.iter().enumerate().map(|(i, f)| edit(i, f)).collect();
                events.push(run(8, "cargo test", false));
                events.push(run(9, "cargo test", true));
                events.push(reply(
                    t,
                    format!(
                        "Renamed `Handle` to `Session` in 7 files; `{m}::Handle` stays as an alias."
                    ),
                ));
                events
            }
        };
        s.handle_agent_events_for(1, events);
        // A rate limit now and then (about one turn in 70).
        if kind == 7 && (t / 9) % 8 == 0 {
            s.active_session_mut()
                .thread
                .push_error("The agent stopped: rate limit reached (429). Try again in a minute.");
        }
    }
    s.handle_agent_events_for(
        1,
        vec![AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::SessionState(SessionActivity::Idle {
                stop_reason: Some("end_turn".into()),
            })),
        }],
    );
}

/// The Session Context dialog on its MCP Registry tab, with a few representative servers.
pub fn scene_mcp_registry(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.active_modal = Some(ActiveModal::SessionSetup);
    s.setup_modal.tab = crate::state::SetupTab::Registry;
    s.setup_modal.runtime_available = [
        ("npx", true),
        ("uvx", false),
        ("docker", true),
        ("dnx", false),
    ]
    .into_iter()
    .map(|(bin, ok)| (bin.to_string(), ok))
    .collect();
    let page: mcp_registry::ServerListResponse = serde_json::from_value(serde_json::json!({
        "servers": [
            {
                "server": {
                    "name": "io.github.modelcontextprotocol/filesystem",
                    "title": "Filesystem",
                    "description": "Secure file operations with configurable access controls: read, write, move and search files inside allowed directories.",
                    "version": "2026.11.3",
                    "repository": { "url": "https://github.com/modelcontextprotocol/servers", "source": "github" },
                    "packages": [{
                        "registryType": "npm",
                        "identifier": "@modelcontextprotocol/server-filesystem",
                        "version": "2026.11.3",
                        "transport": { "type": "stdio" }
                    }]
                },
                "_meta": { "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true } }
            },
            {
                "server": {
                    "name": "io.github.example/postgres",
                    "title": "Postgres",
                    "description": "Read-only SQL access to a PostgreSQL database, with schema inspection.",
                    "version": "0.6.2",
                    "websiteUrl": "https://example.com/postgres-mcp",
                    "packages": [{
                        "registryType": "pypi",
                        "identifier": "postgres-mcp",
                        "version": "0.6.2",
                        "transport": { "type": "stdio" },
                        "environmentVariables": [{
                            "name": "DATABASE_URL",
                            "description": "Connection string, e.g. postgresql://user@localhost/db",
                            "isRequired": true,
                            "isSecret": true
                        }]
                    }]
                },
                "_meta": { "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true } }
            },
            {
                "server": {
                    "name": "com.example.search/web-search",
                    "title": "Web Search",
                    "description": "Hosted web search with page fetching and summaries.",
                    "version": "1.4.0",
                    "remotes": [{
                        "type": "streamable-http",
                        "url": "https://mcp.search.example.com/mcp",
                        "headers": [{ "name": "Authorization", "description": "Bearer API key", "isRequired": true, "isSecret": true }]
                    }]
                },
                "_meta": { "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true } }
            },
            {
                "server": {
                    "name": "io.github.someone/old-weather",
                    "description": "Weather forecasts (superseded by io.github.someone/weather).",
                    "version": "0.2.0",
                    "packages": [{
                        "registryType": "npm",
                        "identifier": "old-weather-mcp",
                        "transport": { "type": "stdio" }
                    }]
                },
                "_meta": { "io.modelcontextprotocol.registry/official": { "status": "deprecated", "isLatest": true } }
            }
        ],
        "metadata": { "nextCursor": "page-2", "count": 4 }
    }))
    .expect("demo registry page parses");
    s.mcp_registry_cache = page.servers;
    s.mcp_registry_next_cursor = page.metadata.next_cursor;
}

/// The MCP Registry tab with the Postgres server's configuration form open.
pub fn scene_mcp_registry_configure(s: &mut AppState) {
    scene_mcp_registry(s);
    let server = s.mcp_registry_cache[1].server.clone();
    s.begin_add_registry_server(server);
}

pub fn scene_settings(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    s.open_settings_modal();
}

pub fn scene_disconnected(s: &mut AppState) {
    reset_isolated_demo_stores(s, true);
    s.reset_workspace_dock();
    s.inspector_tab = InspectorTab::DebugLog;
}

/// Two active sessions rendered side-by-side inside the unified `Dock` + `TabStrip` workspace.
pub fn scene_split(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);
    let sid2 = "sess-mcp".to_string();
    s.handle_agent_events_for(
        1,
        vec![
            AgentEvent::SessionCreated {
                session_id: sid2.clone(),
                cwd: Some(PathBuf::from("/workspace/agentpool-rs")),
                config_options: Vec::new(),
                available_commands: Vec::new(),
                delegation_id: None,
            },
            AgentEvent::SessionEvent {
                session_id: sid2.clone(),
                event: Box::new(AgentEvent::SessionInfoUpdated {
                    session_id: sid2.clone(),
                    title: FieldPatch::Set("Local tools MCP approval progress".into()),
                    updated_at: FieldPatch::Unchanged,
                }),
            },
            AgentEvent::SessionEvent {
                session_id: sid2.clone(),
                event: Box::new(AgentEvent::UserMessageChunk {
                    message_id: "usr-split-2".into(),
                    text: "Audit the local-tools MCP approval flow for write_file and run_command."
                        .into(),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: sid2.clone(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "msg-split-2".into(),
                    text: "Checked `local_tools_mcp.rs`: all mutations (`write_file`, `edit_file`, `run_command`) route through `local_tools_approver` unless `local_tools_trust_agent` is enabled.\n\n- Workspace confinement rejects `..` escapes before approval.\n- Read-only tools stay frictionless inside session directories."
                        .into(),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: sid2.clone(),
                event: Box::new(AgentEvent::SessionState(SessionActivity::Idle {
                    stop_reason: None,
                })),
            },
        ],
    );
    // Keep pane 1 on `sess-arch` and open `sess-mcp` side-by-side in pane 2.
    s.resume_or_switch_session("sess-arch");
    s.open_session_in_split(1, sid2);
}

/// Minimal valid 4×4 RGBA PNG used by demo scenes and headless Media-tab tests.
pub const DEMO_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x08, 0x06, 0x00, 0x00, 0x00, 0xa9, 0xf1, 0x9e,
    0x7e, 0x00, 0x00, 0x00, 0x12, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf0, 0xef, 0xf9, 0xff,
    0x1f, 0x19, 0x33, 0x90, 0x2e, 0x00, 0x00, 0xf9, 0x97, 0x2d, 0x91, 0x64, 0x34, 0xa3, 0x91, 0x00,
    0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// Chat session alongside a multi-tab artifact pane containing File, Diff, and Media tabs.
pub fn scene_workspace_tabs(s: &mut AppState) {
    seed_rich_connected_workspace(s, true);

    let file_path = PathBuf::from("/workspace/agentpool-rs/src/state/workspace.rs");
    s.file_previews.insert(
        file_path.clone(),
        crate::state::FileViewerState {
            path: file_path.clone(),
            language: "rust",
            content: Some(
                "//! Unified multi-pane / tabbed workspace dock state.\n\n\
                 pub enum WorkspaceTab {\n\
                     Session { connection_id: ConnectionId, session_id: Option<String>, subagent_id: Option<String> },\n\
                     File { path: PathBuf },\n\
                     Media { title: String, image: Image, bytes: Option<Arc<[u8]>>, zoom: ImageZoom },\n\
                     Diff { title: String, patch: String, state: DiffState },\n\
                 }\n"
                .into(),
            ),
            truncated: false,
            error: None,
            loading: false,
        },
    );
    let pane_id = s.open_file_in_tab(file_path, true);

    let patch = "\
diff --git a/Cargo.toml b/Cargo.toml
--- a/Cargo.toml
+++ b/Cargo.toml
@@ -1,4 +1,4 @@
 [workspace]
-members = [\".\", \"crates/mcp-registry\"]
+members = [\".\", \"crates/agentpool-core\", \"crates/mcp-registry\"]
 resolver = \"3\"
";
    s.open_diff_in_tab("Diff · Cargo.toml".into(), patch.into(), true);

    let png_bytes: Arc<[u8]> = Arc::from(DEMO_PNG);
    let image = s.image_cache.load(Arc::clone(&png_bytes));
    s.open_media_in_tab("preview.png".into(), image, Some(png_bytes), true);

    // Show the File tab active in the right pane so File + Diff + Media tabs are visible together.
    s.select_pane_tab(pane_id, 0);
}

/// Showcase scene for the newest ACP v2 client capabilities: anchored per-entry Fork/Rewind
/// cursor actions, inline WAV `audio_card`, `StateUpdate.background` strip, and resource-linked
/// prompt suggestion chips.
pub fn scene_acp_v2(s: &mut AppState) {
    seed_acp_v2_scene(s, true);
}

pub fn scene_acp_v2_light(s: &mut AppState) {
    seed_acp_v2_scene(s, false);
}

fn demo_encode_base64(bytes: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((*chunk.get(1).unwrap_or(&0) as u32) << 8)
            | (*chunk.get(2).unwrap_or(&0) as u32);
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TBL[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TBL[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn seed_acp_v2_scene(s: &mut AppState, dark: bool) {
    seed_rich_connected_workspace(s, dark);
    let sid = s.active_session().thread.session_id().unwrap().to_string();
    let wav = agentpool_core::speech::encode_wav_pcm16(&vec![0i16; 24_000], 16_000, 1);
    let wav_b64 = demo_encode_base64(&wav);

    // Push a fresh user turn and bind its canonical message_id so both user-row and
    // assistant-row anchored cursor buttons are visible right above the composer.
    s.active_session_mut().thread.push_user_message(
        "Summarize the build status as a short audio clip and keep cargo watch running in the background.",
        Vec::new(),
    );

    let events = vec![
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::PromptAccepted {
                message_id: "u-v2-checkpoint".into(),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::CursorUpdated {
                session_id: sid.clone(),
                cursor: Some("cur-before-v2".into()),
                anchor: Some(CursorAnchorUi::UserMessage {
                    message_id: "u-v2-checkpoint".into(),
                    position: CursorPositionUi::Before,
                }),
                capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                    can_fork: true,
                    can_rewind: true,
                }),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: "a-v2-reply".into(),
                text: "All 347 workspace tests are green. Here's a brief voice summary, and `cargo watch` is running in the background:".into(),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::AgentAudioChunk {
                message_id: "a-v2-reply".into(),
                mime_type: "audio/wav".into(),
                data_base64: wav_b64,
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::CursorUpdated {
                session_id: sid.clone(),
                cursor: Some("cur-after-v2".into()),
                anchor: Some(CursorAnchorUi::AgentMessage {
                    message_id: "a-v2-reply".into(),
                    position: CursorPositionUi::After,
                }),
                capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                    can_fork: true,
                    can_rewind: true,
                }),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::TerminalUpdated {
                terminal_id: "term-watch".into(),
                command: FieldPatch::Set("cargo watch -x test".into()),
                cwd: FieldPatch::Unchanged,
                output: FieldPatch::Unchanged,
                exit_status: FieldPatch::Unchanged,
                size: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(true),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::SubagentUpdated {
                parent_session_id: sid.clone(),
                session_id: "sub-lint".into(),
                title: FieldPatch::Set("Background clippy audit".into()),
                description: FieldPatch::Unchanged,
                state: FieldPatch::Set(SessionActivity::Running),
                cwd: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(true),
            }),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::BackgroundWorkUpdated(vec![
                BackgroundWorkUi::Terminal {
                    terminal_id: "term-watch".into(),
                },
                BackgroundWorkUi::Subagent {
                    session_id: "sub-lint".into(),
                },
            ])),
        },
        AgentEvent::SessionEvent {
            session_id: sid.clone(),
            event: Box::new(AgentEvent::PromptSuggestionsUpdated(vec![
                PromptSuggestionUi {
                    label: "Review".into(),
                    resource_labels: vec!["src/ui/composer.rs".into()],
                    resource_files: vec![PathBuf::from("src/ui/composer.rs")],
                    raw_blocks: vec![
                        serde_json::json!({ "type": "text", "text": "Review " }),
                        serde_json::json!({
                            "type": "resource_link",
                            "name": "composer.rs",
                            "uri": "file:///workspace/src/ui/composer.rs",
                            "title": "src/ui/composer.rs"
                        }),
                    ],
                },
                "Run benchmarks".into(),
                "Export transcript".into(),
            ])),
        },
        AgentEvent::SessionEvent {
            session_id: sid,
            event: Box::new(AgentEvent::SessionState(SessionActivity::Idle {
                stop_reason: Some("end_turn".into()),
            })),
        },
    ];
    s.handle_agent_events_for(1, events);
}

/// A completed tool call with no content blocks, for demo transcripts.
fn demo_tool(sid: &str, id: &str, title: &str, kind: &str, raw_input: Option<&str>) -> AgentEvent {
    AgentEvent::SessionEvent {
        session_id: sid.to_string(),
        event: Box::new(AgentEvent::ToolCallUpdate {
            id: id.into(),
            title: FieldPatch::Set(title.into()),
            name: None,
            kind: FieldPatch::Set(kind.into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Unchanged,
            locations: FieldPatch::Unchanged,
            raw_input: raw_input.map_or(FieldPatch::Unchanged, |r| FieldPatch::Set(r.into())),
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        }),
    }
}
