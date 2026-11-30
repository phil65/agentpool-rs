//! Cmd+K / Ctrl+K Command Palette modal.
//!
//! Self-contained, decoupled view over [`gpui_kit::component::command::Command`]:
//! callers pass a plain [`PaletteSnapshot`] and an action callback to
//! [`open_command_palette`], receiving a typed [`PaletteAction`] on confirmation.

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, TestSupportExt as _,
    Window,
    component::{
        IconName, IndexPath, WindowExt as _,
        command::{Command, CommandGroup, CommandItem, CommandState},
    },
    div, px,
};

use crate::{
    actions::{
        CloseActiveSession, FindInTranscript, FocusComposer, ForkActiveSession, NewConnection,
        NewSession, NextConnection, OpenAgentsManager, OpenDebugLog, OpenSessionSetup,
        OpenSettings, Quit, SelectWorkspaceDirectory, ToggleChangesPanel, ToggleFilesPanel,
        ToggleSidebar, ToggleTheme, ToggleVoiceInput,
    },
    chat::ConnectionId,
};

/// Action emitted when the user confirms an item in the command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaletteAction {
    NewConnection,
    NextConnection,
    SwitchConnection(ConnectionId),
    ConnectProfile(String),
    ResumeSession(String),
    NewSession,
    ForkSession,
    CloseActiveSession,
    FindInTranscript,
    FocusComposer,
    ExportTranscriptMarkdown,
    ExportTranscriptJson,
    RunSlashCommand(String),
    AttachSkill(String),
    ToggleThemeMode,
    ToggleSidebar,
    ToggleFilesPanel,
    ToggleChangesPanel,
    SplitActiveSession,
    OpenAgentsManager,
    OpenProviders,
    OpenSessionSetup,
    OpenSkillsInspector,
    OpenSettings,
    OpenDebugLog,
    ToggleVoiceInput,
    SelectCwd,
    Quit,
}

/// Plain state snapshot passed when opening the command palette.
#[derive(Debug, Clone, Default)]
pub(crate) struct PaletteSnapshot {
    pub is_connected: bool,
    pub can_fork: bool,
    /// More than one session is open on the active connection, so the active
    /// one can be closed (the last open session always stays).
    pub can_close_session: bool,
    pub can_llm_providers: bool,
    pub has_transcript_entries: bool,
    pub is_dark_mode: bool,
    pub sidebar_open: bool,
    pub is_voice_active: bool,
    /// Open workspace connections as `(connection_id, label, detail)`.
    pub connections: Vec<(ConnectionId, String, String)>,
    /// Saved agent profiles as `(id, name, display_command)`.
    pub profiles: Vec<(String, String, String)>,
    /// Recent sessions as `(session_id, title)`.
    pub sessions: Vec<(String, String)>,
    /// Agent-advertised slash commands as `(name, description)`.
    pub slash_commands: Vec<(String, String)>,
    /// Agent-advertised ACP Agent Skills as `(name, description)`.
    pub skills: Vec<(String, String)>,
}

/// A titled group of palette items paired with their corresponding actions.
pub(crate) type PaletteGroup = (SharedString, Vec<(CommandItem, PaletteAction)>);

/// Build the ordered command-palette groups from `snapshot`.
///
/// Empty groups are omitted so every section index matches the exact `section`
/// coordinate reported by [`Command::on_confirm`].
pub(crate) fn build_palette_groups(snapshot: &PaletteSnapshot) -> Vec<PaletteGroup> {
    let mut groups: Vec<PaletteGroup> = Vec::new();

    // 1. Actions (always present)
    let mut actions: Vec<(CommandItem, PaletteAction)> = Vec::new();

    if snapshot.is_connected {
        actions.push((
            CommandItem::new()
                .label("New Session")
                .icon(IconName::Plus)
                .action(Box::new(NewSession))
                .keywords(["session", "new", "chat", "conversation", "clear"]),
            PaletteAction::NewSession,
        ));
        actions.push((
            CommandItem::new()
                .label("Split Active Session Right")
                .icon(IconName::LayoutDashboard)
                .keywords(["split", "pane", "dock", "side by side", "compare"]),
            PaletteAction::SplitActiveSession,
        ));
    }

    if snapshot.is_connected && snapshot.can_fork {
        actions.push((
            CommandItem::new()
                .label("Fork Current Session")
                .icon(IconName::Copy)
                .action(Box::new(ForkActiveSession))
                .keywords(["fork", "branch", "duplicate", "session"]),
            PaletteAction::ForkSession,
        ));
    }

    if snapshot.can_close_session {
        actions.push((
            CommandItem::new()
                .label("Close Active Session")
                .icon(IconName::Close)
                .action(Box::new(CloseActiveSession))
                .keywords(["close", "session", "tab", "pane"]),
            PaletteAction::CloseActiveSession,
        ));
    }

    if snapshot.has_transcript_entries {
        actions.push((
            CommandItem::new()
                .label("Find in Transcript")
                .icon(IconName::Search)
                .action(Box::new(FindInTranscript))
                .keywords(["find", "search", "grep", "transcript", "messages"]),
            PaletteAction::FindInTranscript,
        ));
        actions.push((
            CommandItem::new()
                .label("Export Transcript as Markdown...")
                .icon(gpui_kit::assets::IconName::FileDown)
                .keywords(["export", "save", "markdown", "md", "transcript", "download"]),
            PaletteAction::ExportTranscriptMarkdown,
        ));
        actions.push((
            CommandItem::new()
                .label("Export Transcript as JSON...")
                .icon(gpui_kit::assets::IconName::FileCode)
                .keywords(["export", "save", "json", "transcript", "download"]),
            PaletteAction::ExportTranscriptJson,
        ));
    }

    actions.push((
        CommandItem::new()
            .label("Manage ACP Agents & Registry...")
            .icon(IconName::Bot)
            .action(Box::new(OpenAgentsManager))
            .keywords(["agent", "agents", "profile", "registry", "connect", "acp"]),
        PaletteAction::OpenAgentsManager,
    ));

    if snapshot.is_connected && snapshot.can_llm_providers {
        actions.push((
            CommandItem::new()
                .label("Configure LLM Providers...")
                .icon(IconName::Settings2)
                .keywords([
                    "providers",
                    "llm",
                    "api",
                    "key",
                    "openai",
                    "anthropic",
                    "endpoint",
                ]),
            PaletteAction::OpenProviders,
        ));
    }

    actions.push((
        CommandItem::new()
            .label("Session Context & MCP Servers...")
            .icon(IconName::Settings2)
            .action(Box::new(OpenSessionSetup))
            .keywords([
                "session",
                "context",
                "system prompt",
                "directories",
                "mcp",
                "servers",
            ]),
        PaletteAction::OpenSessionSetup,
    ));

    actions.push((
        CommandItem::new()
            .label("Inspect Skills (SKILL.md)...")
            .icon(IconName::BookOpen)
            .keywords([
                "skills",
                "skill.md",
                "inspect",
                "agents",
                "claude",
                "instructions",
            ]),
        PaletteAction::OpenSkillsInspector,
    ));

    actions.push((
        CommandItem::new()
            .label("Settings...")
            .icon(IconName::Settings)
            .action(Box::new(OpenSettings))
            .keywords(["settings", "preferences", "config", "options"]),
        PaletteAction::OpenSettings,
    ));

    actions.push((
        CommandItem::new()
            .label("Select Working Directory...")
            .icon(IconName::FolderOpen)
            .action(Box::new(SelectWorkspaceDirectory))
            .keywords(["cwd", "folder", "workspace", "directory", "path"]),
        PaletteAction::SelectCwd,
    ));

    actions.push((
        CommandItem::new()
            .label("Toggle Sessions Sidebar")
            .icon(if snapshot.sidebar_open {
                IconName::PanelLeftClose
            } else {
                IconName::PanelLeftOpen
            })
            .action(Box::new(ToggleSidebar))
            .keywords(["sidebar", "sessions", "panel", "hide", "show"]),
        PaletteAction::ToggleSidebar,
    ));

    actions.push((
        CommandItem::new()
            .label("Toggle Project Files Panel")
            .icon(IconName::Folder)
            .action(Box::new(ToggleFilesPanel))
            .keywords(["files", "tree", "explorer", "project", "folder", "dock"]),
        PaletteAction::ToggleFilesPanel,
    ));

    actions.push((
        CommandItem::new()
            .label("Toggle Git Changes Panel")
            .icon(gpui_kit::assets::IconName::FileCode)
            .action(Box::new(ToggleChangesPanel))
            .keywords(["git", "diff", "changes", "status", "modified", "dock"]),
        PaletteAction::ToggleChangesPanel,
    ));

    actions.push((
        CommandItem::new()
            .label(if snapshot.is_dark_mode {
                "Switch to Light Theme"
            } else {
                "Switch to Dark Theme"
            })
            .icon(if snapshot.is_dark_mode {
                IconName::Sun
            } else {
                IconName::Moon
            })
            .action(Box::new(ToggleTheme))
            .keywords(["theme", "dark", "light", "appearance", "color", "mode"]),
        PaletteAction::ToggleThemeMode,
    ));

    actions.push((
        CommandItem::new()
            .label(if snapshot.is_voice_active {
                "Stop Voice Input"
            } else {
                "Start Voice Input"
            })
            .icon(IconName::Mic)
            .action(Box::new(ToggleVoiceInput))
            .keywords([
                "voice",
                "speech",
                "dictate",
                "dictation",
                "mic",
                "microphone",
                "record",
                "audio",
                "whisper",
            ]),
        PaletteAction::ToggleVoiceInput,
    ));

    actions.push((
        CommandItem::new()
            .label("Open ACP Debug Log")
            .icon(IconName::Inspector)
            .action(Box::new(OpenDebugLog))
            .keywords(["debug", "log", "protocol", "acp", "events", "inspect"]),
        PaletteAction::OpenDebugLog,
    ));

    actions.push((
        CommandItem::new()
            .label("New Agent Connection")
            .icon(IconName::Bot)
            .action(Box::new(NewConnection))
            .keywords(["connection", "agent", "parallel", "workspace", "new", "tab"]),
        PaletteAction::NewConnection,
    ));

    if snapshot.connections.len() > 1 {
        actions.push((
            CommandItem::new()
                .label("Next Agent Connection")
                .icon(IconName::ArrowRight)
                .action(Box::new(NextConnection))
                .keywords(["connection", "agent", "next", "cycle", "switch"]),
            PaletteAction::NextConnection,
        ));
    }

    actions.push((
        CommandItem::new()
            .label("Focus Message Input")
            .icon(IconName::ArrowDown)
            .action(Box::new(FocusComposer))
            .keywords(["focus", "composer", "input", "prompt", "message", "type"]),
        PaletteAction::FocusComposer,
    ));

    actions.push((
        CommandItem::new()
            .label("Quit")
            .icon(IconName::WindowClose)
            .action(Box::new(Quit))
            .keywords(["quit", "exit", "app"]),
        PaletteAction::Quit,
    ));

    groups.push(("Actions".into(), actions));

    // 1b. Active Connections (when multiple connections are open)
    if snapshot.connections.len() > 1 {
        let items = snapshot
            .connections
            .iter()
            .map(|(id, name, detail)| {
                let label = if detail.trim().is_empty() {
                    name.clone()
                } else {
                    format!("{name} — {detail}")
                };
                (
                    CommandItem::new()
                        .label(label)
                        .icon(IconName::Bot)
                        .keywords([
                            "connection",
                            "agent",
                            "switch",
                            name.as_str(),
                            detail.as_str(),
                        ]),
                    PaletteAction::SwitchConnection(*id),
                )
            })
            .collect();
        groups.push(("Active Connections".into(), items));
    }

    // 2. Slash Commands (when non-empty)
    if !snapshot.slash_commands.is_empty() {
        let items = snapshot
            .slash_commands
            .iter()
            .map(|(name, description)| {
                let clean_name = name.trim_start_matches('/');
                let label = if description.trim().is_empty() {
                    format!("/{clean_name}")
                } else {
                    format!("/{clean_name} — {description}")
                };
                let mut keywords: Vec<SharedString> = vec![
                    "slash".into(),
                    "command".into(),
                    clean_name.to_string().into(),
                ];
                if !description.trim().is_empty() {
                    keywords.push(description.clone().into());
                }
                (
                    CommandItem::new()
                        .label(label)
                        .icon(IconName::SquareTerminal)
                        .keywords(keywords),
                    PaletteAction::RunSlashCommand(name.clone()),
                )
            })
            .collect();
        groups.push(("Slash Commands".into(), items));
    }

    // 3. Agent Skills (when non-empty)
    if !snapshot.skills.is_empty() {
        let items = snapshot
            .skills
            .iter()
            .map(|(name, description)| {
                let label = if description.trim().is_empty() {
                    name.clone()
                } else {
                    format!("{name} — {description}")
                };
                let mut keywords: Vec<SharedString> =
                    vec!["skill".into(), "agent skill".into(), name.clone().into()];
                if !description.trim().is_empty() {
                    keywords.push(description.clone().into());
                }
                (
                    CommandItem::new()
                        .label(label)
                        .icon(IconName::BookOpen)
                        .keywords(keywords),
                    PaletteAction::AttachSkill(name.clone()),
                )
            })
            .collect();
        groups.push(("Agent Skills".into(), items));
    }

    // 3. Switch Agent Profile (when non-empty)
    if !snapshot.profiles.is_empty() {
        let items = snapshot
            .profiles
            .iter()
            .map(|(id, name, display_command)| {
                let mut keywords: Vec<SharedString> = vec![
                    "agent".into(),
                    "profile".into(),
                    "connect".into(),
                    "switch".into(),
                ];
                if !display_command.trim().is_empty() {
                    keywords.push(display_command.clone().into());
                }
                if !id.trim().is_empty() {
                    keywords.push(id.clone().into());
                }
                (
                    CommandItem::new()
                        .label(name.clone())
                        .icon(IconName::Bot)
                        .keywords(keywords),
                    PaletteAction::ConnectProfile(id.clone()),
                )
            })
            .collect();
        groups.push(("Switch Agent Profile".into(), items));
    }

    // 4. Recent Sessions (when connected and non-empty)
    if snapshot.is_connected && !snapshot.sessions.is_empty() {
        let items = snapshot
            .sessions
            .iter()
            .map(|(session_id, title)| {
                let label = if title.trim().is_empty() {
                    session_id.clone()
                } else {
                    title.clone()
                };
                let mut keywords: Vec<SharedString> = vec![
                    "session".into(),
                    "resume".into(),
                    "history".into(),
                    "recent".into(),
                ];
                if !session_id.trim().is_empty() {
                    keywords.push(session_id.clone().into());
                }
                (
                    CommandItem::new()
                        .label(label)
                        .icon(IconName::FileText)
                        .keywords(keywords),
                    PaletteAction::ResumeSession(session_id.clone()),
                )
            })
            .collect();
        groups.push(("Recent Sessions".into(), items));
    }

    groups
}

/// Extract the action-only matrix from built [`PaletteGroup`]s for lightweight
/// index lookup and unit testing.
pub(crate) fn extract_action_groups(
    groups: &[PaletteGroup],
) -> Vec<(SharedString, Vec<PaletteAction>)> {
    groups
        .iter()
        .map(|(heading, items)| {
            (
                heading.clone(),
                items.iter().map(|(_, action)| action.clone()).collect(),
            )
        })
        .collect()
}

/// Resolve an [`IndexPath`] reported by [`Command::on_confirm`] back to its
/// deterministic [`PaletteAction`].
pub(crate) fn resolve_palette_action(
    groups: &[(SharedString, Vec<PaletteAction>)],
    index: IndexPath,
) -> Option<PaletteAction> {
    groups
        .get(index.section)
        .and_then(|(_, actions)| actions.get(index.row))
        .cloned()
}

type PaletteActionHandler = Rc<dyn Fn(PaletteAction, &mut Window, &mut App) + 'static>;

/// Interactive command-palette view rendered inside a modal [`gpui_kit::component::dialog::Dialog`].
pub(crate) struct CommandPaletteView {
    command_state: Entity<CommandState>,
    groups: Vec<PaletteGroup>,
    action_groups: Rc<Vec<(SharedString, Vec<PaletteAction>)>>,
    on_action: PaletteActionHandler,
}

impl CommandPaletteView {
    pub(crate) fn new(
        snapshot: PaletteSnapshot,
        on_action: PaletteActionHandler,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let command_state = cx.new(|cx| CommandState::new(window, cx));
        let groups = build_palette_groups(&snapshot);
        let action_groups = Rc::new(extract_action_groups(&groups));

        Self {
            command_state,
            groups,
            action_groups,
            on_action,
        }
    }
}

impl Focusable for CommandPaletteView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.command_state.focus_handle(cx)
    }
}

impl Render for CommandPaletteView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut command = Command::new(&self.command_state)
            .placeholder("Type a command or search...")
            .highlight_matches(true)
            .bordered(false)
            .max_h(px(360.));

        for (ix, (heading, items)) in self.groups.iter().enumerate() {
            if ix > 0 {
                command = command.separator();
            }
            let group = CommandGroup::new()
                .label(heading.clone())
                .items(items.iter().map(|(item, _)| item.clone()));
            command = command.group(group);
        }

        let action_groups = self.action_groups.clone();
        let on_action = self.on_action.clone();
        // Note: on an empty-query Escape press, `Command` invokes `on_cancel`
        // synchronously and then propagates `Cancel` to the hosting `Dialog`,
        // which performs `window.close_dialog(cx)` once (avoiding double-pop if
        // another dialog is open underneath).
        let command = command.on_confirm(move |index, window, cx| {
            if let Some(action) = resolve_palette_action(&action_groups, index) {
                window.close_dialog(cx);
                on_action(action, window, cx);
            }
        });

        div()
            .id("command-palette")
            .test_support()
            .w_full()
            .child(command)
    }
}

/// Open the Command Palette dialog and focus its search field.
pub(crate) fn open_command_palette(
    snapshot: PaletteSnapshot,
    on_action: PaletteActionHandler,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| CommandPaletteView::new(snapshot, on_action, window, cx));
    let initial_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            view.focus_handle(cx).focus(window, cx);
        }

        dialog
            .width(px(520.))
            .p_0()
            .close_button(false)
            .keyboard(true)
            .overlay_closable(true)
            .child(view.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_snapshot_omits_connection_only_actions_and_sessions() {
        let snapshot = PaletteSnapshot {
            is_connected: false,
            can_fork: true,
            can_close_session: false,
            can_llm_providers: false,
            has_transcript_entries: false,
            is_dark_mode: false,
            sidebar_open: false,
            is_voice_active: false,
            connections: Vec::new(),
            profiles: Vec::new(),
            sessions: vec![("sess-1".into(), "Previous chat".into())],
            slash_commands: Vec::new(),
            skills: Vec::new(),
        };

        let groups = build_palette_groups(&snapshot);
        let action_groups = extract_action_groups(&groups);

        assert_eq!(action_groups.len(), 1);
        assert_eq!(action_groups[0].0.as_ref(), "Actions");
        assert_eq!(
            action_groups[0].1,
            vec![
                PaletteAction::OpenAgentsManager,
                PaletteAction::OpenSessionSetup,
                PaletteAction::OpenSkillsInspector,
                PaletteAction::OpenSettings,
                PaletteAction::SelectCwd,
                PaletteAction::ToggleSidebar,
                PaletteAction::ToggleFilesPanel,
                PaletteAction::ToggleChangesPanel,
                PaletteAction::ToggleThemeMode,
                PaletteAction::ToggleVoiceInput,
                PaletteAction::OpenDebugLog,
                PaletteAction::NewConnection,
                PaletteAction::FocusComposer,
                PaletteAction::Quit,
            ]
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(0)),
            Some(PaletteAction::OpenAgentsManager)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(9).section(0)),
            Some(PaletteAction::ToggleVoiceInput)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(10).section(0)),
            Some(PaletteAction::OpenDebugLog)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(1)),
            None
        );
    }

    #[test]
    fn connected_snapshot_builds_all_groups_and_resolves_index_paths() {
        let snapshot = PaletteSnapshot {
            is_connected: true,
            can_fork: true,
            can_close_session: false,
            can_llm_providers: false,
            has_transcript_entries: true,
            is_dark_mode: true,
            sidebar_open: true,
            is_voice_active: false,
            connections: Vec::new(),
            profiles: vec![
                ("p1".into(), "Claude".into(), "claude --acp".into()),
                ("p2".into(), "Codex".into(), "codex acp".into()),
            ],
            sessions: vec![
                ("s1".into(), "Refactor auth".into()),
                ("s2".into(), String::new()),
            ],
            slash_commands: vec![
                ("compact".into(), "Compact conversation context".into()),
                ("/help".into(), String::new()),
            ],
            skills: vec![(
                "pdf-processing".into(),
                "Extract text and tables from PDFs".into(),
            )],
        };

        let groups = build_palette_groups(&snapshot);
        let action_groups = extract_action_groups(&groups);

        let headings: Vec<&str> = action_groups.iter().map(|(h, _)| h.as_ref()).collect();
        assert_eq!(
            headings,
            vec![
                "Actions",
                "Slash Commands",
                "Agent Skills",
                "Switch Agent Profile",
                "Recent Sessions",
            ]
        );

        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(0)),
            Some(PaletteAction::NewSession)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(1).section(0)),
            Some(PaletteAction::SplitActiveSession)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(2).section(0)),
            Some(PaletteAction::ForkSession)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(3).section(0)),
            Some(PaletteAction::FindInTranscript)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(4).section(0)),
            Some(PaletteAction::ExportTranscriptMarkdown)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(5).section(0)),
            Some(PaletteAction::ExportTranscriptJson)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(15).section(0)),
            Some(PaletteAction::ToggleVoiceInput)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(16).section(0)),
            Some(PaletteAction::OpenDebugLog)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(1)),
            Some(PaletteAction::RunSlashCommand("compact".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(1).section(1)),
            Some(PaletteAction::RunSlashCommand("/help".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(2)),
            Some(PaletteAction::AttachSkill("pdf-processing".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(3)),
            Some(PaletteAction::ConnectProfile("p1".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(1).section(3)),
            Some(PaletteAction::ConnectProfile("p2".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(4)),
            Some(PaletteAction::ResumeSession("s1".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(1).section(4)),
            Some(PaletteAction::ResumeSession("s2".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(2).section(4)),
            None
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(5)),
            None
        );
    }

    #[test]
    fn empty_middle_groups_keep_section_indices_contiguous() {
        let snapshot = PaletteSnapshot {
            is_connected: true,
            can_fork: false,
            can_close_session: false,
            can_llm_providers: false,
            has_transcript_entries: false,
            is_dark_mode: false,
            sidebar_open: true,
            is_voice_active: false,
            connections: Vec::new(),
            profiles: vec![("p1".into(), "Agent".into(), "agent".into())],
            sessions: vec![("s1".into(), "Session 1".into())],
            slash_commands: Vec::new(),
            skills: Vec::new(),
        };

        let groups = build_palette_groups(&snapshot);
        let action_groups = extract_action_groups(&groups);

        let headings: Vec<&str> = action_groups.iter().map(|(h, _)| h.as_ref()).collect();
        assert_eq!(
            headings,
            vec!["Actions", "Switch Agent Profile", "Recent Sessions"]
        );

        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(0)),
            Some(PaletteAction::NewSession)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(1).section(0)),
            Some(PaletteAction::SplitActiveSession)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(2).section(0)),
            Some(PaletteAction::OpenAgentsManager)
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(1)),
            Some(PaletteAction::ConnectProfile("p1".into()))
        );
        assert_eq!(
            resolve_palette_action(&action_groups, IndexPath::new(0).section(2)),
            Some(PaletteAction::ResumeSession("s1".into()))
        );
    }
    #[test]
    fn keymap_actions_appear_with_their_preconditions() {
        let mut snapshot = PaletteSnapshot {
            is_connected: true,
            ..PaletteSnapshot::default()
        };
        let actions = |snapshot: &PaletteSnapshot| {
            extract_action_groups(&build_palette_groups(snapshot))
                .remove(0)
                .1
        };

        let base = actions(&snapshot);
        assert!(base.contains(&PaletteAction::FocusComposer));
        assert_eq!(base.last(), Some(&PaletteAction::Quit));
        assert!(!base.contains(&PaletteAction::CloseActiveSession));
        assert!(!base.contains(&PaletteAction::NextConnection));

        snapshot.can_close_session = true;
        snapshot.connections = vec![
            (1, "A".into(), String::new()),
            (2, "B".into(), String::new()),
        ];
        let full = actions(&snapshot);
        assert!(full.contains(&PaletteAction::CloseActiveSession));
        assert!(full.contains(&PaletteAction::NextConnection));
    }
}
