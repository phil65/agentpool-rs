//! Self-contained UI demo fixture seeder for visual inspection and screenshots.
//!
//! Invoked via `--demo` or `--demo=<scene>` (with optional `--theme=light|dark`).
//! Uses isolated temporary config stores so running demos never modifies the
//! user's real `agents.json` or `settings.json`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use agentpool_core::{
    services::agent::{
        AcpLaunchConfig, AgentEvent, AgentProfile, AgentProfileStore, AgentRequest,
        ConfigOptionKindUi, ConfigOptionUi, ConfigSelectOption, CostInfo, ElicitationChoice,
        ElicitationField, ElicitationFieldKind, ElicitationModeUi, FieldPatch, McpServerConfig,
        PendingElicitation, PendingPermission, PermissionOptionUi, PlanContentUi, PlanItemStatus,
        PlanItemUi, PlanSnapshot, PromptCapabilitiesInfo, SessionActivity, SessionCapabilitiesInfo,
        SessionSummary, SlashCommandUi, TerminalExitInfo, TextFormat, TokenUsageBreakdown,
        ToolCallBlock, ToolCallLocationUi,
    },
    settings::{AppSettingsStore, McpServerPreset, ThemePreference},
};
use async_channel::unbounded;
use gpui_kit::{App, AppContext as _, Entity, Window, component::ThemeMode};

use crate::{chat::ChatAI, theme::change_color_mode};

/// Named UI scenes available via `--demo=<scene>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoScene {
    /// Multi-connection workspace with subagent tree, Markdown/code/Mermaid, diff, live ANSI terminal, plan & suggestions.
    Full,
    /// Active permission request, form elicitation questionnaire, and queued follow-up prompts.
    Overlays,
    /// Read-only inspection of a nested child subagent transcript with breadcrumb header & footer.
    Subagent,
    /// Opens the Cmd/Ctrl+K Command Palette with live Kbd bindings and Active Connections.
    Palette,
    /// Opens the Manage ACP Agents & Registry sheet.
    Agents,
    /// Opens the Session Context & MCP Servers sheet with Stdio/HTTP/ACP presets.
    Setup,
    /// Opens the Settings sheet.
    Settings,
    /// Clean disconnected state with saved profiles ready to connect.
    Disconnected,
    /// Multi-pane DockArea showcase: primary session + pinned subagent split + docked Right file viewer + Bottom ACP Debug Log dock.
    Split,
    /// Multi-agent side-by-side split: primary Claude Code session + pinned AgentPool session + Bottom ACP Debug Log dock.
    SplitAgents,
}

/// Parsed CLI options for `--demo` / `--theme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemoOptions {
    pub scene: DemoScene,
    pub theme: Option<ThemeMode>,
}

impl DemoScene {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "full" | "default" | "workspace" => Self::Full,
            "overlays" | "permissions" | "elicitation" => Self::Overlays,
            "subagent" | "subagents" => Self::Subagent,
            "palette" | "command-palette" | "cmdk" => Self::Palette,
            "agents" | "registry" => Self::Agents,
            "setup" | "context" | "mcp" => Self::Setup,
            "settings" => Self::Settings,
            "disconnected" | "empty" => Self::Disconnected,
            "split" | "dock" => Self::Split,
            "split-agents" | "multi-agent" => Self::SplitAgents,
            other => {
                tracing::warn!("Unknown --demo scene `{other}`, falling back to `full`");
                Self::Full
            }
        }
    }
}

/// Parse `--demo[=<scene>]` and optional `--theme=light|dark` from process arguments.
pub fn parse_demo_options_from_args<I, S>(args: I) -> Option<DemoOptions>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut scene: Option<DemoScene> = None;
    let mut theme: Option<ThemeMode> = None;

    let mut iter = args.into_iter().peekable();
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--demo" {
            let next_scene = iter
                .peek()
                .map(|n| n.as_ref())
                .filter(|n| !n.starts_with('-'))
                .map(DemoScene::parse);
            if let Some(parsed) = next_scene {
                iter.next();
                scene = Some(parsed);
            } else {
                scene = Some(DemoScene::Full);
            }
        } else if let Some(val) = s.strip_prefix("--demo=") {
            scene = Some(DemoScene::parse(val));
        } else if s == "--theme" {
            if let Some(val) = iter.next() {
                theme = parse_theme_mode(val.as_ref());
            }
        } else if let Some(val) = s.strip_prefix("--theme=") {
            theme = parse_theme_mode(val);
        }
    }

    scene.map(|scene| DemoOptions { scene, theme })
}

fn parse_theme_mode(raw: &str) -> Option<ThemeMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "light" => Some(ThemeMode::Light),
        "dark" => Some(ThemeMode::Dark),
        _ => None,
    }
}

/// Construct a fully seeded `ChatAI` view for visual inspection without touching user config files.
pub fn build_demo_view(options: DemoOptions, window: &mut Window, cx: &mut App) -> Entity<ChatAI> {
    if let Some(mode) = options.theme {
        change_color_mode(mode, window, cx);
    }

    let tmp_root = std::env::temp_dir().join(format!("agentpool-rs-demo-{}", std::process::id()));
    let mut profiles = AgentProfileStore::empty(tmp_root.join("agents.json"));
    profiles.upsert(AgentProfile::custom(
        "claude-code",
        "Claude Code",
        "claude-agent-acp",
        vec!["--stdio".into()],
        BTreeMap::new(),
    ));
    profiles.upsert(AgentProfile::custom(
        "agentpool",
        "AgentPool",
        "agentpool",
        vec!["serve-acp".into()],
        BTreeMap::new(),
    ));
    profiles.upsert(AgentProfile::registry(
        "codex-acp",
        "Codex CLI",
        "codex-acp",
        BTreeMap::new(),
    ));
    profiles.upsert(AgentProfile::remote(
        "contexter-remote",
        "Contexter (Remote ACP)",
        "wss://contexter.local:8765/acp",
        Some("demo-bearer-token".to_string()),
        BTreeMap::new(),
    ));

    let mut settings = AppSettingsStore::empty(tmp_root.join("settings.json"));
    settings.settings_mut().theme = match options.theme {
        Some(ThemeMode::Light) => ThemePreference::Light,
        Some(ThemeMode::Dark) => ThemePreference::Dark,
        None => ThemePreference::Dark,
    };
    settings.settings_mut().sidebar_open = true;
    settings.settings_mut().desktop_notifications = false;
    settings.settings_mut().pinned_session_ids = vec!["sess-refactor".into()];
    settings.settings_mut().default_additional_directories =
        vec![PathBuf::from("/workspace/shared-types")];
    settings.settings_mut().default_system_prompt =
        Some("Prefer concise, idiomatic Rust with zero warnings.".into());
    settings.settings_mut().mcp_server_presets = vec![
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
        McpServerPreset::enabled(McpServerConfig::Acp {
            name: "sqlite-tunnel".into(),
            command: PathBuf::from("uvx"),
            args: vec![
                "mcp-server-sqlite".into(),
                "--db-path".into(),
                "dev.db".into(),
            ],
            env: BTreeMap::new(),
        }),
        McpServerPreset {
            enabled: false,
            server: McpServerConfig::Http {
                name: "docs-search".into(),
                url: "https://mcp.docs.example.com/sse".into(),
                headers: BTreeMap::new(),
            },
        },
    ];

    let (req_tx_1, _req_rx_1) = unbounded::<AgentRequest>();
    let (_ev_tx_1, ev_rx_1) = unbounded::<AgentEvent>();

    let chat = cx.new(|cx| {
        ChatAI::new_with_channels(
            AcpLaunchConfig {
                agent_command: None,
                cwd: PathBuf::from("/workspace/agentpool-rs"),
            },
            profiles,
            settings,
            req_tx_1,
            ev_rx_1,
            window,
            cx,
        )
    });

    if options.scene == DemoScene::Disconnected {
        return chat;
    }

    chat.update(cx, |this, cx| {
        seed_workspace_state(this, options.scene, window, cx);
    });

    // Dialogs & sheets require `base::Root` to be mounted first, so defer them by one tick.
    let deferred_scene = options.scene;
    let chat_for_modal = chat.clone();
    window.defer(cx, move |window, cx| {
        chat_for_modal.update(cx, |this, cx| match deferred_scene {
            DemoScene::Palette => this.open_command_palette(window, cx),
            DemoScene::Agents => this.open_agents_manager_sheet(window, cx),
            DemoScene::Setup => this.open_session_setup_sheet(window, cx),
            DemoScene::Settings => this.open_settings_sheet(window, cx),
            _ => {}
        });
    });

    chat
}

fn demo_capabilities() -> SessionCapabilitiesInfo {
    SessionCapabilitiesInfo {
        can_delete_session: true,
        can_fork_session: true,
        can_set_title: true,
        can_archive_session: true,
        can_additional_directories: true,
        can_system_prompt: true,
        can_mcp_stdio: true,
        can_mcp_http: true,
        can_mcp_acp: true,
        prompt: PromptCapabilitiesInfo {
            image: true,
            audio: false,
            embedded_context: true,
            skill: true,
        },
        ..Default::default()
    }
}

fn demo_config_options() -> Vec<ConfigOptionUi> {
    vec![
        ConfigOptionUi {
            id: "model".into(),
            name: "Model".into(),
            description: Some("Active reasoning model".into()),
            kind: ConfigOptionKindUi::Select {
                current_value: "claude-sonnet-4".into(),
                options: vec![
                    ConfigSelectOption {
                        value: "claude-sonnet-4".into(),
                        name: "Claude Sonnet 4".into(),
                    },
                    ConfigSelectOption {
                        value: "claude-opus-4".into(),
                        name: "Claude Opus 4".into(),
                    },
                ],
            },
        },
        ConfigOptionUi {
            id: "thinking".into(),
            name: "Thinking".into(),
            description: Some("Extended reasoning trace".into()),
            kind: ConfigOptionKindUi::Boolean {
                current_value: true,
            },
        },
    ]
}

fn demo_commands() -> Vec<SlashCommandUi> {
    vec![
        SlashCommandUi {
            name: "compact".into(),
            description: "Compact conversation context".into(),
            input_hint: None,
            is_skill: false,
            path: None,
        },
        SlashCommandUi {
            name: "review".into(),
            description: "Audit staged changes".into(),
            input_hint: Some("branch".into()),
            is_skill: false,
            path: None,
        },
        SlashCommandUi {
            name: "code-review".into(),
            description: "Structured Rust & GPUI review skill".into(),
            input_hint: None,
            is_skill: true,
            path: Some(PathBuf::from(".skills/code-review/SKILL.md")),
        },
        SlashCommandUi {
            name: "pdf-processing".into(),
            description: "Extract tables and summaries from PDFs".into(),
            input_hint: None,
            is_skill: true,
            path: Some(PathBuf::from(".skills/pdf-processing/SKILL.md")),
        },
    ]
}

fn seed_workspace_state(
    chat: &mut ChatAI,
    scene: DemoScene,
    window: &mut Window,
    cx: &mut gpui_kit::Context<ChatAI>,
) {
    let conn1 = chat.active_connection_id;
    let caps = demo_capabilities();

    // 1. Connect primary agent (Claude Code) with 3 sessions, 2 concurrently open
    chat.active_connection_mut().active_profile_id = Some("claude-code".into());
    chat.handle_agent_events_for(
        conn1,
        vec![
            AgentEvent::Connected {
                agent_name: "Claude Code".into(),
                agent_version: Some("1.4.2".into()),
                session_id: "sess-refactor".into(),
                config_options: demo_config_options(),
                available_commands: demo_commands(),
                auth_methods: vec![],
                capabilities: caps.clone(),
            },
            AgentEvent::SessionCreated {
                session_id: "sess-ansi".into(),
                cwd: Some(PathBuf::from("/workspace/agentpool-rs")),
                config_options: demo_config_options(),
                available_commands: demo_commands(),
                delegation_id: None,
            },
            AgentEvent::SessionsListed {
                sessions: vec![
                    SessionSummary {
                        session_id: "sess-refactor".into(),
                        cwd: PathBuf::from("/workspace/agentpool-rs"),
                        additional_directories: vec![PathBuf::from("/workspace/acp-spec")],
                        title: Some("Refactor ACP runtime".into()),
                        updated_at: Some("2026-11-28T01:45:00Z".into()),
                        archived: false,
                    },
                    SessionSummary {
                        session_id: "sess-ansi".into(),
                        cwd: PathBuf::from("/workspace/agentpool-rs"),
                        additional_directories: Vec::new(),
                        title: Some("Fix terminal ANSI colors".into()),
                        updated_at: Some("2026-11-28T01:20:00Z".into()),
                        archived: false,
                    },
                    SessionSummary {
                        session_id: "sess-release".into(),
                        cwd: PathBuf::from("/workspace/docs"),
                        additional_directories: Vec::new(),
                        title: Some("v0.2 Release checklist".into()),
                        updated_at: Some("2026-11-27T19:10:00Z".into()),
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

    // Focus back on sess-refactor and stream an unread background reply in sess-ansi
    chat.focus_open_session("sess-refactor", cx);
    chat.handle_agent_events_for(
        conn1,
        vec![
            AgentEvent::SessionInfoUpdated {
                session_id: "sess-refactor".into(),
                title: FieldPatch::Set("Refactor ACP runtime".into()),
                updated_at: FieldPatch::Unchanged,
            },
            AgentEvent::SessionEvent {
                session_id: "sess-ansi".into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "ansi-reply-1".into(),
                    text: "Fixed 256-color palette mapping in `TerminalBuffer`.".into(),
                }),
            },
        ],
        window,
        cx,
    );

    // 2. Populate rich transcript on sess-refactor (user msg, thinking, code + Mermaid, diff, live terminal, subagent tree, compaction, plan, usage, suggestions)
    let diff_patch = "\
--- a/src/handler.rs
+++ b/src/handler.rs
@@ -16,7 +16,13 @@
 pub async fn handle_incoming(
     this: WeakEntity<ChatAI>,
+    connection_id: ConnectionId,
     event_rx: Receiver<AgentEvent>,
     cx: &mut AsyncWindowContext,
 ) {
+    while let Ok(first) = event_rx.recv().await {
+        let mut batch = vec![first];
+        this.update_in(cx, |chat, w, cx| chat.handle_agent_events_for(connection_id, batch, w, cx));
+    }
 }
";
    let terminal_bytes =
        b"\x1b[1;32m   Compiling\x1b[0m agentpool-rs v0.1.0 (/workspace/agentpool-rs)\n\
\x1b[1;32m    Finished\x1b[0m `test` profile [unoptimized + debuginfo] in 4.18s\n\
\x1b[1;36m     Running\x1b[0m unittests src/main.rs\n\n\
test actions::tests::default_key_bindings_parse ... \x1b[32mok\x1b[0m\n\
test persistence::tests::write_atomic_roundtrips ... \x1b[32mok\x1b[0m\n\
test chat::ui_tests::multi_connection_workspace ... \x1b[32mok\x1b[0m\n\n\
test result: \x1b[1;32mok\x1b[0m. 78 passed; 0 failed; 0 ignored\n"
            .to_vec();

    let assistant_markdown = "\
I split the workspace into isolated `AgentConnection` entries routed by `ConnectionId`:

```rust
pub(crate) fn handle_agent_events_for(
    &mut self,
    connection_id: ConnectionId,
    events: Vec<AgentEvent>,
) {
    for event in events {
        self.apply_single_agent_event_for(connection_id, event);
    }
}
```

```mermaid
flowchart LR
    UI[\"ChatAI View\"] --> Conn1[\"Claude Code (Conn 1)\"]
    UI --> Conn2[\"AgentPool (Conn 2)\"]
    Conn1 --> S1[\"OpenSession map\"]
    Conn2 --> S2[\"OpenSession map\"]
```
";

    let session_events = vec![
        AgentEvent::UserMessageChunk {
            message_id: "u-1".into(),
            text: "Add multi-connection workspaces so we can run Claude Code and AgentPool side by side, then run `cargo test`.".into(),
        },
        AgentEvent::AgentThoughtChunk {
            message_id: "a-1".into(),
            text: "Moving `open_sessions`, `capabilities`, and `cwd` onto `AgentConnection` keeps each ACP worker isolated and guarantees clean task cancellation when closing a connection.".into(),
        },
        AgentEvent::AgentMessageChunk {
            message_id: "a-1".into(),
            text: assistant_markdown.into(),
        },
        AgentEvent::ToolCallUpdate {
            id: "tc-diff".into(),
            title: FieldPatch::Set("Edit src/handler.rs".into()),
            kind: FieldPatch::Set("edit".into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Set(vec![ToolCallBlock::Diff {
                patch: Some(diff_patch.into()),
                changed_files: 1,
            }]),
            locations: FieldPatch::Set(vec![ToolCallLocationUi {
                path: PathBuf::from("src/handler.rs"),
                line: Some(16),
            }]),
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        },
        AgentEvent::TerminalUpdated {
            terminal_id: "term-test".into(),
            command: FieldPatch::Set("cargo test".into()),
            cwd: FieldPatch::Set(PathBuf::from("/workspace/agentpool-rs")),
            output: FieldPatch::Set(terminal_bytes),
            exit_status: FieldPatch::Set(TerminalExitInfo {
                exit_code: Some(0),
                signal: None,
            }),
            size: FieldPatch::Set((88, 12)),
            cancellable: FieldPatch::Set(false),
        },
        AgentEvent::ToolCallUpdate {
            id: "tc-term".into(),
            title: FieldPatch::Set("Run cargo test".into()),
            kind: FieldPatch::Set("execute".into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Set(vec![ToolCallBlock::Terminal {
                terminal_id: "term-test".into(),
            }]),
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        },
        AgentEvent::SubagentUpdated {
            parent_session_id: "sess-refactor".into(),
            session_id: "sub-audit".into(),
            title: FieldPatch::Set("Test & Docs Auditor".into()),
            description: FieldPatch::Set("Verifying ACP v2 conformance tests".into()),
            state: FieldPatch::Set(SessionActivity::Running),
            cwd: FieldPatch::Set(PathBuf::from("/workspace/agentpool-rs")),
            cancellable: FieldPatch::Set(true),
        },
        AgentEvent::SubagentEvent {
            session_id: "sub-audit".into(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: "sub-m1".into(),
                text: "Checking `src/services/agent/client/tests.rs` and headless GPUI tests — all 78 assertions pass with 0 warnings.".into(),
            }),
        },
        AgentEvent::SubagentUpdated {
            parent_session_id: "sub-audit".into(),
            session_id: "sub-docs".into(),
            title: FieldPatch::Set("Docs Checker".into()),
            description: FieldPatch::Set("Checking architecture.md links".into()),
            state: FieldPatch::Set(SessionActivity::Idle { stop_reason: None }),
            cwd: FieldPatch::Set(PathBuf::from("/workspace/agentpool-rs")),
            cancellable: FieldPatch::Set(false),
        },
        AgentEvent::CompactionUpdate {
            id: "cmp-1".into(),
            status: FieldPatch::Set("completed".into()),
            summary: FieldPatch::Set(
                "Compacted earlier protocol exploration turns (saved 18.4k tokens).".into(),
            ),
            error: FieldPatch::Unchanged,
        },
        AgentEvent::UsageUpdated {
            used: 42_600,
            size: 200_000,
            cost: FieldPatch::Set(CostInfo {
                amount: 0.14,
                currency: "USD".into(),
            }),
        },
        AgentEvent::SessionState(SessionActivity::Running),
        AgentEvent::TurnTokenUsage(TokenUsageBreakdown {
            total_tokens: 24_850,
            input_tokens: 18_400,
            output_tokens: 2_350,
            thought_tokens: Some(4_100),
            cached_read_tokens: Some(14_200),
            cached_write_tokens: Some(1_850),
        }),
        AgentEvent::SessionState(SessionActivity::Idle {
            stop_reason: Some("EndTurn".into()),
        }),
        AgentEvent::PlanUpdated(PlanSnapshot {
            plan_id: "plan-1".into(),
            content: PlanContentUi::Items(vec![
                PlanItemUi {
                    content: "Move open_sessions & capabilities into AgentConnection".into(),
                    status: PlanItemStatus::Completed,
                    priority: "high".into(),
                },
                PlanItemUi {
                    content: "Route batched handler events by ConnectionId".into(),
                    status: PlanItemStatus::Completed,
                    priority: "high".into(),
                },
                PlanItemUi {
                    content: "Polish sidebar Agents switcher & visual contrast".into(),
                    status: PlanItemStatus::InProgress,
                    priority: "medium".into(),
                },
                PlanItemUi {
                    content: "Document remaining unstable extensions".into(),
                    status: PlanItemStatus::Pending,
                    priority: "low".into(),
                },
            ]),
        }),
        AgentEvent::PromptSuggestionsUpdated(vec![
            "Run clippy across the workspace".into(),
            "Explain how SessionRouting maps subagents".into(),
            "Commit these changes".into(),
        ]),
    ];

    let wrapped: Vec<AgentEvent> = session_events
        .into_iter()
        .map(|ev| AgentEvent::SessionEvent {
            session_id: "sess-refactor".into(),
            event: Box::new(ev),
        })
        .collect();
    chat.handle_agent_events_for(conn1, wrapped, window, cx);

    // Attach one skill chip in the composer for visual inspection
    chat.attach_skill("code-review".into(), cx);

    // 3. Add a second parallel agent connection (AgentPool on /workspace/docs) with a background unread reply
    let (req_tx_2, _req_rx_2) = unbounded::<AgentRequest>();
    let (_ev_tx_2, ev_rx_2) = unbounded::<AgentEvent>();
    let conn2 = chat.add_connection_with_channels(
        PathBuf::from("/workspace/docs"),
        req_tx_2,
        ev_rx_2,
        window,
        cx,
    );
    chat.active_connection_mut().active_profile_id = Some("agentpool".into());
    chat.handle_agent_events_for(
        conn2,
        vec![AgentEvent::Connected {
            agent_name: "AgentPool".into(),
            agent_version: Some("0.9.1".into()),
            session_id: "docs-1".into(),
            config_options: vec![],
            available_commands: vec![],
            auth_methods: vec![],
            capabilities: caps,
        }],
        window,
        cx,
    );

    // Switch back to Connection 1 and deliver a background unread update on Connection 2
    chat.switch_connection(conn1, cx);
    chat.handle_agent_events_for(
        conn2,
        vec![AgentEvent::SessionEvent {
            session_id: "docs-1".into(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: "docs-m1".into(),
                text: "Finished updating API docs.".into(),
            }),
        }],
        window,
        cx,
    );

    // 4. Apply scene-specific overlays or modals
    match scene {
        DemoScene::Full | DemoScene::Disconnected => {}
        DemoScene::Subagent => {
            chat.inspect_subagent(Some("sub-audit".into()), cx);
        }
        DemoScene::Overlays => {
            chat.handle_agent_events_for(
                conn1,
                vec![
                    AgentEvent::SessionEvent {
                        session_id: "sess-refactor".into(),
                        event: Box::new(AgentEvent::SessionState(SessionActivity::RequiresAction)),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "sess-refactor".into(),
                        event: Box::new(AgentEvent::PermissionRequested(PendingPermission {
                            request_id: 42,
                            title: "Run shell command: cargo clippy --all-targets".into(),
                            description: Some(
                                "The agent wants to run clippy in /workspace/agentpool-rs".into(),
                            ),
                            options: vec![
                                PermissionOptionUi {
                                    option_id: "allow-once".into(),
                                    name: "Allow once".into(),
                                    is_allow: true,
                                },
                                PermissionOptionUi {
                                    option_id: "allow-session".into(),
                                    name: "Always allow".into(),
                                    is_allow: true,
                                },
                                PermissionOptionUi {
                                    option_id: "reject".into(),
                                    name: "Deny".into(),
                                    is_allow: false,
                                },
                            ],
                        })),
                    },
                    AgentEvent::SessionEvent {
                        session_id: "sess-refactor".into(),
                        event: Box::new(AgentEvent::ElicitationRequested(PendingElicitation {
                            request_id: 99,
                            message: "Select deployment target for release build".into(),
                            mode: ElicitationModeUi::Form {
                                title: Some("Release Configuration".into()),
                                description: Some(
                                    "Choose target environment and changelog scope.".into(),
                                ),
                                fields: vec![
                                    ElicitationField {
                                        name: "replicas".into(),
                                        label: "Canary replicas".into(),
                                        description: Some(
                                            "Instances that get the build first".into(),
                                        ),
                                        required: true,
                                        kind: ElicitationFieldKind::Integer {
                                            default: Some(2),
                                            minimum: Some(1),
                                            maximum: Some(10),
                                        },
                                    },
                                    ElicitationField {
                                        name: "release_date".into(),
                                        label: "Release date".into(),
                                        description: None,
                                        required: false,
                                        kind: ElicitationFieldKind::Text {
                                            default: None,
                                            min_length: None,
                                            max_length: None,
                                            format: Some(TextFormat::Date),
                                        },
                                    },
                                    ElicitationField {
                                        name: "channel".into(),
                                        label: "Release channel".into(),
                                        description: Some("Where to publish artifacts".into()),
                                        required: true,
                                        kind: ElicitationFieldKind::SingleSelect {
                                            options: vec![
                                                ElicitationChoice {
                                                    value: "nightly".into(),
                                                    label: "Nightly".into(),
                                                    description: Some(
                                                        "Automated preview build".into(),
                                                    ),
                                                },
                                                ElicitationChoice {
                                                    value: "stable".into(),
                                                    label: "Stable".into(),
                                                    description: Some(
                                                        "Tagged production release".into(),
                                                    ),
                                                },
                                            ],
                                            default: Some("nightly".into()),
                                        },
                                    },
                                ],
                            },
                        })),
                    },
                ],
                window,
                cx,
            );
            chat.active_session_mut().message_queue.enqueue(
                "After clippy passes, summarize the diff for the PR description.".into(),
                vec![],
                vec![],
            );
        }
        DemoScene::Split => {
            let conn_id = chat.active_connection_id;
            chat.open_session_in_split(
                conn_id,
                "sess-refactor".into(),
                Some("sub-audit".into()),
                window,
                cx,
            );
            // Dock a real SKILL.md preview in the Right dock
            let skill_dir = std::env::temp_dir()
                .join(format!("agentpool-rs-demo-skill-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&skill_dir);
            let skill_path = skill_dir.join("SKILL.md");
            let _ = std::fs::write(
                &skill_path,
                "---\nname: code-review\ndescription: Review GPUI & ACP v2 changes for safety, a11y IDs, and async hygiene.\n---\n\n# Code Review Skill\n\n1. Verify `src/services/agent/` and `src/thread/` remain 100% GPUI-free.\n2. Confirm repeated rows and side-by-side dock panes use unique AccessKit IDs.\n3. Ensure no blocking filesystem or network I/O runs inside GPUI `render`.\n4. Run `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`.\n",
            );
            chat.open_file_in_dock(
                skill_path,
                Some("Skill: code-review — SKILL.md".to_string()),
                None,
                window,
                cx,
            );
            // Open the live ACP Debug Log bottom dock
            chat.toggle_debug_log_dock(window, cx);
        }
        DemoScene::SplitAgents => {
            // Open the second live AgentPool connection's session side-by-side with Claude Code
            if let Some(second_conn) = chat.connections.get(1) {
                let second_conn_id = second_conn.id;
                if let Some(second_sid) = second_conn.active_session_id().map(str::to_string) {
                    chat.open_session_in_split(second_conn_id, second_sid, None, window, cx);
                }
            }
            chat.toggle_debug_log_dock(window, cx);
        }
        DemoScene::Palette | DemoScene::Agents | DemoScene::Setup | DemoScene::Settings => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_demo_and_theme_cli_flags() {
        assert_eq!(parse_demo_options_from_args(["chatai"]), None);
        assert_eq!(
            parse_demo_options_from_args(["chatai", "--demo"]),
            Some(DemoOptions {
                scene: DemoScene::Full,
                theme: None,
            })
        );
        assert_eq!(
            parse_demo_options_from_args(["chatai", "--demo=overlays", "--theme=light"]),
            Some(DemoOptions {
                scene: DemoScene::Overlays,
                theme: Some(ThemeMode::Light),
            })
        );
        assert_eq!(
            parse_demo_options_from_args(["chatai", "--demo", "palette", "--theme", "dark"]),
            Some(DemoOptions {
                scene: DemoScene::Palette,
                theme: Some(ThemeMode::Dark),
            })
        );
    }
}
