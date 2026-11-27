use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use async_channel::{Receiver, Sender, unbounded};
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, PathPromptOptions, Render, SharedString, Styled as _,
    Subscription, Window,
    component::{
        ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, StyledExt as _, ThemeMode,
        TitleBar,
        alert::Alert,
        button::*,
        diff::{DiffFile, DiffState},
        h_flex,
        input::{InputEvent, InputState, TextareaState},
        label::Label,
        message_scroller::{MessageScroller, MessageScrollerState},
        questionnaire::{QuestionnaireEvent, QuestionnaireState},
        select::{SelectEvent, SelectState},
        spinner::Spinner,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    handler::{handle_incoming, handle_outgoing},
    services::agent::{
        AcpLaunchConfig, AgentEvent, AgentLaunchTarget, AgentProfile, AgentProfileStore,
        AgentRequest, ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi, ConnectionStatus,
        ElicitationDecision, ElicitationModeUi, PermissionDecision, RegistryAgent, RegistryIndex,
        SessionActivity, SessionSetupOptions, SessionSummary, SlashCommandUi,
    },
    settings::{AppSettings, AppSettingsStore, ThemePreference},
    theme::change_color_mode,
    thread::{
        AcpThread, DebugDirection, DebugLog, MessageQueue, QueueEntryId, SessionListState,
        ThreadChange, ThreadEntry,
    },
    ui::{
        EntryViewState,
        agents::{open_agents_manager_sheet, render_connect_bar},
        command_palette::{PaletteAction, PaletteSnapshot, open_command_palette},
        composer::{active_slash_matches, render_composer},
        elicitation::{create_elicitation_questionnaire, submission_to_values},
        file_viewer::open_file_viewer_sheet,
        overlays::{
            open_debug_log_sheet, render_auth_card, render_elicitation_card,
            render_message_queue_bar, render_permission_bar, render_plan_bar,
        },
        session_setup::open_session_setup_sheet,
        settings::{SettingsSheetContext, open_settings_sheet},
        sidebar::render_sessions_sidebar,
        status_bar::render_status_bar,
        transcript::{render_empty_state, render_entry},
    },
};

pub struct ChatAI {
    pub(crate) command_input: Entity<InputState>,
    pub(crate) profile_select: Entity<SelectState<Vec<SharedString>>>,
    pub(crate) agent_profiles: AgentProfileStore,
    pub(crate) settings_store: AppSettingsStore,
    pub(crate) registry_cache: Option<RegistryIndex>,
    pub(crate) registry_icons: BTreeMap<String, PathBuf>,
    pub(crate) selected_profile_id: Option<String>,
    pub(crate) active_profile_id: Option<String>,
    pub(crate) session_setup: SessionSetupOptions,
    pub(crate) slash_autocomplete_dismissed: bool,
    pub(crate) renaming_session_id: Option<String>,
    pub(crate) rename_session_input: Entity<InputState>,
    pub(crate) text_input: Entity<TextareaState>,
    pub(crate) thread: Entity<AcpThread>,
    /// Currently inspected subagent `session_id` (`None` = root active session).
    pub(crate) viewed_subagent_id: Option<String>,
    /// Parent session IDs whose subagent tree nodes are collapsed in the sidebar.
    pub(crate) collapsed_subagent_nodes: HashSet<String>,
    pub(crate) session_list: SessionListState,
    pub(crate) debug_log: Entity<DebugLog>,
    pub(crate) entry_view_state: EntryViewState,
    pub(crate) diff_states: HashMap<String, (String, Entity<DiffState>)>,
    pub(crate) active_elicitation: Option<(u64, Entity<QuestionnaireState>, Subscription)>,
    pub(crate) message_queue: MessageQueue,
    pub(crate) scroller: Entity<MessageScrollerState>,
    pub(crate) request_tx: Sender<AgentRequest>,
    pub(crate) config_selects:
        HashMap<String, (Entity<SelectState<Vec<SharedString>>>, Subscription)>,
    pub(crate) attached_files: Vec<PathBuf>,
    pub(crate) selected_skills: Vec<String>,
    pub(crate) connection_status: ConnectionStatus,
    pub(crate) cwd: PathBuf,
    pub(crate) last_error: Option<String>,
    pub(crate) sidebar_open: bool,
    pub(crate) plan_expanded: bool,
}

impl ChatAI {
    pub fn view(window: &mut Window, cx: &mut App) -> Entity<ChatAI> {
        cx.new(|cx| ChatAI::new(window, cx))
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut launch_config = AcpLaunchConfig::from_env();
        let agent_profiles = AgentProfileStore::load_default();
        let settings_store = AppSettingsStore::load_default();

        // Apply saved last_cwd unless the user passed --cwd explicitly on CLI
        let cli_has_cwd = std::env::args().any(|a| a == "--cwd" || a.starts_with("--cwd="));
        if !cli_has_cwd
            && let Some(saved_cwd) = settings_store.settings().last_cwd.clone()
            && saved_cwd.is_dir()
        {
            launch_config.cwd = saved_cwd;
        }

        // Apply persisted theme preference on startup
        match settings_store.settings().theme {
            ThemePreference::Light => change_color_mode(ThemeMode::Light, window, cx),
            ThemePreference::Dark => change_color_mode(ThemeMode::Dark, window, cx),
            ThemePreference::System => {}
        }

        let (event_tx, event_rx) = unbounded::<AgentEvent>();
        let (request_tx, request_rx) = unbounded::<AgentRequest>();

        // Spawn ACP v2 worker on background executor
        cx.background_executor()
            .spawn(handle_outgoing(request_rx, event_tx))
            .detach();

        let auto_cmd = launch_config.agent_command.clone();
        let auto_cwd = launch_config.cwd.clone();
        let this = Self::new_with_channels(
            launch_config,
            agent_profiles,
            settings_store,
            request_tx.clone(),
            event_rx,
            window,
            cx,
        );

        // Auto-connect if --agent / ACP_AGENT was provided
        if let Some(command) = auto_cmd {
            let _ = request_tx.try_send(AgentRequest::Connect {
                target: AgentLaunchTarget::CommandLine(command),
                cwd: auto_cwd,
                setup: this.session_setup.clone(),
            });
        }

        this
    }

    pub(crate) fn new_with_channels(
        launch_config: AcpLaunchConfig,
        agent_profiles: AgentProfileStore,
        settings_store: AppSettingsStore,
        request_tx: Sender<AgentRequest>,
        event_rx: Receiver<AgentEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Spawn foreground event consumer with window access
        cx.spawn_in(window, async move |this, cx| {
            handle_incoming(this, event_rx, cx).await;
        })
        .detach();

        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let thread = cx.new(|_cx| AcpThread::new());
        let debug_log = cx.new(|_cx| DebugLog::default());

        let selected_profile_id = agent_profiles.default_profile().map(|p| p.id.clone());
        let profile_labels: Vec<SharedString> = agent_profiles
            .profiles()
            .iter()
            .map(|p| SharedString::from(p.name.clone()))
            .collect();
        let selected_profile_ix = selected_profile_id.as_deref().and_then(|id| {
            agent_profiles
                .profiles()
                .iter()
                .position(|p| p.id == id)
                .map(IndexPath::new)
        });
        let profile_select =
            cx.new(|cx| SelectState::new(profile_labels, selected_profile_ix, window, cx));

        cx.subscribe_in(
            &profile_select,
            window,
            |this, _entity, event: &SelectEvent<Vec<SharedString>>, _window, cx| {
                if let SelectEvent::Confirm(Some(selected_name)) = event
                    && let Some(profile) = this
                        .agent_profiles
                        .profiles()
                        .iter()
                        .find(|p| p.name == selected_name.as_ref())
                {
                    this.selected_profile_id = Some(profile.id.clone());
                    cx.notify();
                }
            },
        )
        .detach();

        let initial_cmd = launch_config.agent_command.clone().unwrap_or_default();
        let command_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("Quick ACP v2 command (e.g. agentpool serve-acp)");
            if !initial_cmd.is_empty() {
                input.set_value(&initial_cmd, window, cx);
            }
            input
        });

        // Connect when pressing Enter in the agent command input
        cx.subscribe_in(
            &command_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.connect_agent(cx);
                }
            },
        )
        .detach();

        let text_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 4)
                .soft_wrap(true)
                .submit_on_enter(true)
                .placeholder("Ask the ACP agent anything... (Enter to send, Shift+Enter for newline)")
        });

        // Handle Enter/Cmd+Enter submit and live `/slash` command autocomplete in the composer
        cx.subscribe_in(
            &text_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.slash_autocomplete_dismissed = false;
                    cx.notify();
                }
                InputEvent::PressEnter { secondary, shift } => {
                    if *shift {
                        return;
                    }
                    if !secondary {
                        let matches = active_slash_matches(this, cx);
                        if let Some(top) = matches.first() {
                            let cmd = top.clone();
                            this.select_available_command(&cmd, window, cx);
                            return;
                        }
                    }
                    this.submit_prompt(window, cx);
                }
                _ => {}
            },
        )
        .detach();

        let rename_session_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("New session title...")
        });
        cx.subscribe_in(
            &rename_session_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_rename_session(window, cx);
                }
            },
        )
        .detach();

        let initial_settings = settings_store.settings().clone();
        let mut session_list = SessionListState::default();
        session_list.set_show_archived(initial_settings.show_archived_sessions);

        let initial_setup = SessionSetupOptions {
            additional_directories: initial_settings.default_additional_directories,
            system_prompt: initial_settings.default_system_prompt,
            mcp_servers: Vec::new(),
        };

        Self {
            command_input,
            profile_select,
            agent_profiles,
            settings_store,
            registry_cache: None,
            registry_icons: BTreeMap::new(),
            selected_profile_id,
            active_profile_id: None,
            session_setup: initial_setup,
            slash_autocomplete_dismissed: false,
            renaming_session_id: None,
            rename_session_input,
            text_input,
            thread,
            viewed_subagent_id: None,
            collapsed_subagent_nodes: HashSet::new(),
            session_list,
            debug_log,
            entry_view_state: EntryViewState::new(),
            diff_states: HashMap::new(),
            active_elicitation: None,
            message_queue: MessageQueue::default(),
            scroller,
            request_tx,
            config_selects: HashMap::new(),
            attached_files: vec![],
            selected_skills: vec![],
            connection_status: ConnectionStatus::Disconnected,
            cwd: launch_config.cwd,
            last_error: None,
            sidebar_open: initial_settings.sidebar_open,
            plan_expanded: true,
        }
    }

    pub fn handle_agent_event(
        &mut self,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut became_idle = false;

        // 0. Record incoming ACP event in debug log
        self.record_incoming_event(&event, cx);

        // 1. Update connection & session-list UI state
        match &event {
            AgentEvent::Connecting { command } => {
                self.connection_status = ConnectionStatus::Connecting(command.clone());
                self.last_error = None;
            }
            AgentEvent::AuthRequired {
                agent_name,
                agent_version,
                methods,
                message,
            } => {
                self.connection_status = ConnectionStatus::AuthRequired {
                    agent_name: agent_name.clone(),
                    agent_version: agent_version.clone(),
                    methods: methods.clone(),
                    message: message.clone(),
                    in_progress: None,
                };
                self.message_queue.pause();
                self.last_error = None;
            }
            AgentEvent::AuthInProgress { method_name } => {
                if let ConnectionStatus::AuthRequired { in_progress, .. } =
                    &mut self.connection_status
                {
                    *in_progress = Some(method_name.clone());
                }
            }
            AgentEvent::Connected {
                agent_name,
                agent_version,
                session_id,
                config_options,
                auth_methods,
                ..
            } => {
                self.connection_status = ConnectionStatus::Connected {
                    agent_name: agent_name.clone(),
                    agent_version: agent_version.clone(),
                    session_id: session_id.clone(),
                    auth_methods: auth_methods.clone(),
                };
                self.session_list
                    .ensure_present(session_id, &self.cwd, None);
                self.last_error = None;
                self.apply_config_options(config_options.clone(), window, cx);
                self.apply_profile_default_config_options(config_options, cx);
            }
            AgentEvent::Disconnected { reason } => {
                self.connection_status = ConnectionStatus::Disconnected;
                self.active_profile_id = None;
                self.renaming_session_id = None;
                self.viewed_subagent_id = None;
                self.collapsed_subagent_nodes.clear();
                self.selected_skills.clear();
                self.config_selects.clear();
                self.session_list.clear();
                self.message_queue.clear();
                if let Some(reason) = reason {
                    self.last_error = Some(reason.clone());
                }
            }
            AgentEvent::SessionCreated {
                session_id,
                config_options,
                ..
            } => {
                if let ConnectionStatus::Connected {
                    session_id: current_sid,
                    ..
                } = &mut self.connection_status
                {
                    *current_sid = session_id.clone();
                }
                self.session_list
                    .ensure_present(session_id, &self.cwd, None);
                self.apply_config_options(config_options.clone(), window, cx);
            }
            AgentEvent::SessionResuming { session_id, title } => {
                if let ConnectionStatus::Connected {
                    session_id: current_sid,
                    ..
                } = &mut self.connection_status
                {
                    *current_sid = session_id.clone();
                }
                self.session_list
                    .ensure_present(session_id, &self.cwd, title.clone());
            }
            AgentEvent::SessionResumed {
                session_id,
                title,
                config_options,
                ..
            } => {
                if let ConnectionStatus::Connected {
                    session_id: current_sid,
                    ..
                } = &mut self.connection_status
                {
                    *current_sid = session_id.clone();
                }
                self.session_list
                    .ensure_present(session_id, &self.cwd, title.clone());
                self.apply_config_options(config_options.clone(), window, cx);
            }
            AgentEvent::SessionsListed {
                sessions,
                next_cursor,
                append,
            } => {
                self.session_list
                    .apply_listed(sessions.clone(), next_cursor.clone(), *append);
                if let Some(active_sid) = self.connection_status.active_session_id() {
                    let active_title = self.thread.read(cx).title().map(str::to_string);
                    let sid_owned = active_sid.to_string();
                    self.session_list
                        .ensure_present(&sid_owned, &self.cwd, active_title);
                }
            }
            AgentEvent::SessionDeleted { session_id } => {
                if self.renaming_session_id.as_deref() == Some(session_id.as_str()) {
                    self.renaming_session_id = None;
                }
                self.session_list.remove(session_id);
            }
            AgentEvent::SessionArchived {
                session_id,
                archived,
            } => {
                self.session_list.set_archived(session_id, *archived);
            }
            AgentEvent::SessionInfoUpdated {
                session_id,
                title,
                updated_at,
            } => {
                self.session_list
                    .apply_info_update(session_id, title, updated_at);
            }
            AgentEvent::ConfigOptionsUpdated(options) => {
                self.apply_config_options(options.clone(), window, cx);
            }
            AgentEvent::SessionState(activity) => {
                if let SessionActivity::Idle { stop_reason } = activity {
                    became_idle = true;
                    if let Some(reason) = stop_reason {
                        tracing::debug!("ACP v2 session idle (stop_reason={reason})");
                    }
                }
            }
            AgentEvent::Error(err) => {
                self.session_list.set_loading(false);
                self.message_queue.cancel_pending_steer();
                if !self.connection_status.is_connected() {
                    self.last_error = Some(err.clone());
                }
            }
            AgentEvent::PromptAccepted { .. }
            | AgentEvent::UserMessageChunk { .. }
            | AgentEvent::UserMessagePatch { .. }
            | AgentEvent::AgentMessageChunk { .. }
            | AgentEvent::AgentImageChunk { .. }
            | AgentEvent::AgentMessagePatch { .. }
            | AgentEvent::AgentThoughtChunk { .. }
            | AgentEvent::AgentThoughtPatch { .. }
            | AgentEvent::ToolCallUpdate { .. }
            | AgentEvent::ToolCallContentChunk { .. }
            | AgentEvent::TerminalUpdated { .. }
            | AgentEvent::TerminalOutputChunk { .. }
            | AgentEvent::CompactionUpdate { .. }
            | AgentEvent::CompactionSummaryChunk { .. }
            | AgentEvent::ReplayComplete
            | AgentEvent::AvailableCommandsUpdated(_)
            | AgentEvent::PromptSuggestionsUpdated(_)
            | AgentEvent::CursorUpdated { .. }
            | AgentEvent::UsageUpdated { .. }
            | AgentEvent::PlanUpdated(_)
            | AgentEvent::PlanRemoved { .. }
            | AgentEvent::PermissionRequested(_)
            | AgentEvent::PermissionCancelled { .. }
            | AgentEvent::ElicitationRequested(_)
            | AgentEvent::ElicitationCancelled { .. }
            | AgentEvent::ElicitationCompleted { .. }
            | AgentEvent::SubagentUpdated { .. }
            | AgentEvent::SessionMessagePatch { .. }
            | AgentEvent::SessionMessageChunk { .. }
            | AgentEvent::SubagentEvent { .. }
            | AgentEvent::McpMessageHandled { .. }
            | AgentEvent::Notice(_) => {}
        }

        // 2. Apply event to the headless AcpThread state machine (routing subagents recursively)
        let viewed_sid = self.viewed_subagent_id.clone();
        let change = self.thread.update(cx, |thread, cx| {
            let change = thread.apply_event_for_view(&event, viewed_sid.as_deref());
            cx.notify();
            change
        });

        // 3. Sync EntryViewState, DiffState cache, Elicitation state & MessageScroller
        if matches!(change, ThreadChange::Reset) {
            self.entry_view_state.reset();
            self.diff_states.clear();
            self.active_elicitation = None;
            self.viewed_subagent_id = None;
            self.collapsed_subagent_nodes.clear();
            self.selected_skills.clear();
            self.message_queue.clear();
        }
        self.sync_tool_diff_state(&change, cx);
        self.sync_active_elicitation(window, cx);
        let auto_changed = {
            let root = self.thread.read(cx);
            let viewed = self.viewed_thread(root);
            self.entry_view_state.sync_auto_expand_thought(viewed)
        };
        let expected_len = self.viewed_thread(self.thread.read(cx)).entries().len();
        self.sync_scroller(change, &auto_changed, expected_len, cx);

        // 4. Auto-dispatch next queued follow-up prompt when the turn finishes
        if became_idle
            && self.connection_status.is_connected()
            && !self.thread.read(cx).is_replaying()
            && let Some(queued) = self.message_queue.on_turn_idle()
        {
            self.dispatch_prompt(queued.content, queued.files, queued.skills, cx);
        }

        cx.notify();
    }

    fn record_incoming_event(&mut self, event: &AgentEvent, cx: &mut Context<Self>) {
        let (direction, kind, summary) = match event {
            AgentEvent::Connecting { command } => {
                (DebugDirection::System, "connecting", command.clone())
            }
            AgentEvent::AuthRequired { agent_name, .. } => {
                (DebugDirection::Incoming, "auth_required", agent_name.clone())
            }
            AgentEvent::AuthInProgress { method_name } => {
                (DebugDirection::System, "auth_login", method_name.clone())
            }
            AgentEvent::Connected {
                agent_name,
                session_id,
                ..
            } => (
                DebugDirection::Incoming,
                "connected",
                format!("{agent_name} (session {session_id})"),
            ),
            AgentEvent::Disconnected { reason } => (
                DebugDirection::System,
                "disconnected",
                reason.clone().unwrap_or_else(|| "clean".to_string()),
            ),
            AgentEvent::SessionCreated { session_id, .. } => {
                (DebugDirection::Incoming, "session/new", session_id.clone())
            }
            AgentEvent::SessionResuming { session_id, .. } => (
                DebugDirection::System,
                "session/resume",
                format!("replaying {session_id}"),
            ),
            AgentEvent::SessionResumed { session_id, .. } => (
                DebugDirection::Incoming,
                "session/resumed",
                session_id.clone(),
            ),
            AgentEvent::SessionsListed {
                sessions,
                next_cursor,
                ..
            } => (
                DebugDirection::Incoming,
                "session/list",
                format!(
                    "{} session(s){}",
                    sessions.len(),
                    if next_cursor.is_some() { " (+more)" } else { "" }
                ),
            ),
            AgentEvent::SessionDeleted { session_id } => (
                DebugDirection::Incoming,
                "session/delete",
                session_id.clone(),
            ),
            AgentEvent::SessionArchived {
                session_id,
                archived,
            } => (
                DebugDirection::Incoming,
                if *archived {
                    "session/archive"
                } else {
                    "session/unarchive"
                },
                session_id.clone(),
            ),
            AgentEvent::SessionInfoUpdated { session_id, .. } => (
                DebugDirection::Incoming,
                "session_info_update",
                session_id.clone(),
            ),
            AgentEvent::PromptAccepted { message_id } => (
                DebugDirection::Incoming,
                "prompt_accepted",
                message_id.clone(),
            ),
            AgentEvent::UserMessageChunk { message_id, text } => (
                DebugDirection::Incoming,
                "user_message_chunk",
                format!("{message_id} (+{} chars)", text.len()),
            ),
            AgentEvent::UserMessagePatch { message_id, .. } => (
                DebugDirection::Incoming,
                "user_message",
                message_id.clone(),
            ),
            AgentEvent::AgentMessageChunk { message_id, text } => (
                DebugDirection::Incoming,
                "agent_message_chunk",
                format!("{message_id} (+{} chars)", text.len()),
            ),
            AgentEvent::AgentImageChunk {
                message_id,
                mime_type,
                ..
            } => (
                DebugDirection::Incoming,
                "agent_image",
                format!("{message_id} ({mime_type})"),
            ),
            AgentEvent::AgentMessagePatch { message_id, .. } => (
                DebugDirection::Incoming,
                "agent_message",
                message_id.clone(),
            ),
            AgentEvent::AgentThoughtChunk { message_id, text } => (
                DebugDirection::Incoming,
                "agent_thought_chunk",
                format!("{message_id} (+{} chars)", text.len()),
            ),
            AgentEvent::AgentThoughtPatch { message_id, .. } => (
                DebugDirection::Incoming,
                "agent_thought",
                message_id.clone(),
            ),
            AgentEvent::ToolCallUpdate { id, .. } => {
                (DebugDirection::Incoming, "tool_call_update", id.clone())
            }
            AgentEvent::ToolCallContentChunk { id, .. } => (
                DebugDirection::Incoming,
                "tool_call_content_chunk",
                id.clone(),
            ),
            AgentEvent::TerminalUpdated { terminal_id, .. } => (
                DebugDirection::Incoming,
                "terminal_update",
                terminal_id.clone(),
            ),
            AgentEvent::TerminalOutputChunk { terminal_id, bytes } => (
                DebugDirection::Incoming,
                "terminal_output_chunk",
                format!("{terminal_id} (+{} bytes)", bytes.len()),
            ),
            AgentEvent::CompactionUpdate { id, .. } => (
                DebugDirection::Incoming,
                "compaction_update",
                id.clone(),
            ),
            AgentEvent::CompactionSummaryChunk { id, text } => (
                DebugDirection::Incoming,
                "compaction_summary_chunk",
                format!("{id} (+{} chars)", text.len()),
            ),
            AgentEvent::SessionState(activity) => (
                DebugDirection::Incoming,
                "state_update",
                match activity {
                    SessionActivity::Running => "running".to_string(),
                    SessionActivity::RequiresAction => "requires_action".to_string(),
                    SessionActivity::Idle { stop_reason } => {
                        format!("idle ({})", stop_reason.as_deref().unwrap_or("none"))
                    }
                },
            ),
            AgentEvent::ReplayComplete => (
                DebugDirection::Incoming,
                "replay_complete",
                "history replayed".to_string(),
            ),
            AgentEvent::ConfigOptionsUpdated(opts) => (
                DebugDirection::Incoming,
                "config_option_update",
                format!("{} option(s)", opts.len()),
            ),
            AgentEvent::AvailableCommandsUpdated(cmds) => (
                DebugDirection::Incoming,
                "available_commands_update",
                format!("{} command(s)", cmds.len()),
            ),
            AgentEvent::PromptSuggestionsUpdated(suggestions) => (
                DebugDirection::Incoming,
                "prompt_suggestions_update",
                format!("{} suggestion(s)", suggestions.len()),
            ),
            AgentEvent::CursorUpdated { session_id, cursor } => (
                DebugDirection::Incoming,
                "cursor_update",
                format!(
                    "{session_id} -> {}",
                    cursor.as_deref().unwrap_or("none")
                ),
            ),
            AgentEvent::UsageUpdated { used, size, .. } => (
                DebugDirection::Incoming,
                "usage_update",
                format!("{used} / {size} tokens"),
            ),
            AgentEvent::PlanUpdated(p) => (
                DebugDirection::Incoming,
                "plan_update",
                p.plan_id.clone(),
            ),
            AgentEvent::PlanRemoved { plan_id } => (
                DebugDirection::Incoming,
                "plan_removed",
                plan_id.clone(),
            ),
            AgentEvent::PermissionRequested(p) => (
                DebugDirection::Incoming,
                "request_permission",
                format!("#{} {}", p.request_id, p.title),
            ),
            AgentEvent::PermissionCancelled { request_id } => (
                DebugDirection::Incoming,
                "$/cancel_request",
                format!("permission #{request_id}"),
            ),
            AgentEvent::ElicitationRequested(e) => (
                DebugDirection::Incoming,
                "elicitation/create",
                format!("#{} {}", e.request_id, e.message),
            ),
            AgentEvent::ElicitationCancelled { request_id } => (
                DebugDirection::Incoming,
                "$/cancel_request",
                format!("elicitation #{request_id}"),
            ),
            AgentEvent::ElicitationCompleted { elicitation_id } => (
                DebugDirection::Incoming,
                "elicitation/complete",
                elicitation_id.clone(),
            ),
            AgentEvent::SubagentUpdated {
                parent_session_id,
                session_id,
                title,
                ..
            } => (
                DebugDirection::Incoming,
                "subagent_update",
                match title {
                    crate::services::agent::FieldPatch::Set(t) => {
                        format!("{parent_session_id} -> {session_id} ({t})")
                    }
                    _ => format!("{parent_session_id} -> {session_id}"),
                },
            ),
            AgentEvent::SessionMessagePatch { message_id, .. } => (
                DebugDirection::Incoming,
                "session_message",
                message_id.clone(),
            ),
            AgentEvent::SessionMessageChunk { message_id, text } => (
                DebugDirection::Incoming,
                "session_message_chunk",
                format!("{message_id} (+{} chars)", text.len()),
            ),
            AgentEvent::SubagentEvent { session_id, event } => (
                DebugDirection::Incoming,
                "subagent/update",
                format!("{session_id}: {}", summarize_subagent_event(event)),
            ),
            AgentEvent::McpMessageHandled {
                server_id,
                method,
                is_error,
            } => (
                DebugDirection::Incoming,
                "mcp/message",
                format!(
                    "{server_id}: {method}{}",
                    if *is_error { " (error)" } else { "" }
                ),
            ),
            AgentEvent::Notice(msg) => (DebugDirection::Incoming, "notice", msg.clone()),
            AgentEvent::Error(err) => (DebugDirection::System, "error", err.clone()),
        };

        self.debug_log.update(cx, |log, cx| {
            log.push(direction, kind, summary);
            cx.notify();
        });
    }

    pub(crate) fn record_outgoing(
        &mut self,
        kind: &str,
        summary: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let summary = summary.into();
        self.debug_log.update(cx, |log, cx| {
            log.push(DebugDirection::Outgoing, kind, summary);
            cx.notify();
        });
    }

    fn sync_active_elicitation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let front = self.thread.read(cx).pending_elicitations().first().cloned();
        let Some(elicit) = front else {
            self.active_elicitation = None;
            return;
        };

        if self
            .active_elicitation
            .as_ref()
            .is_some_and(|(id, _, _)| *id == elicit.request_id)
        {
            return;
        }

        self.active_elicitation = None;
        let Some(state) = create_elicitation_questionnaire(&elicit, window, cx) else {
            return;
        };

        let request_id = elicit.request_id;
        let fields = match &elicit.mode {
            ElicitationModeUi::Form { fields, .. } => fields.clone(),
            ElicitationModeUi::Url { .. } => Vec::new(),
        };

        let sub = cx.subscribe_in(
            &state,
            window,
            move |this, _entity, event: &QuestionnaireEvent, window, cx| {
                if let QuestionnaireEvent::Submit(submission) = event {
                    let values = submission_to_values(&fields, submission);
                    this.respond_elicitation(
                        request_id,
                        ElicitationDecision::Accept(values),
                        window,
                        cx,
                    );
                }
            },
        );

        self.active_elicitation = Some((request_id, state, sub));
    }

    pub(crate) fn respond_elicitation(
        &mut self,
        request_id: u64,
        decision: ElicitationDecision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thread.update(cx, |thread, cx| {
            thread.resolve_elicitation(request_id);
            cx.notify();
        });
        if self
            .active_elicitation
            .as_ref()
            .is_some_and(|(id, _, _)| *id == request_id)
        {
            self.active_elicitation = None;
        }
        let label = match &decision {
            ElicitationDecision::Accept(vals) => {
                format!("#{request_id} accept ({} fields)", vals.len())
            }
            ElicitationDecision::Decline => format!("#{request_id} decline"),
            ElicitationDecision::Cancel => format!("#{request_id} cancel"),
        };
        self.record_outgoing("elicitation/respond", label, cx);
        let _ = self.request_tx.try_send(AgentRequest::RespondElicitation {
            request_id,
            decision,
        });
        self.sync_active_elicitation(window, cx);
        cx.notify();
    }

    fn sync_tool_diff_state(&mut self, change: &ThreadChange, cx: &mut Context<Self>) {
        let indices: Vec<usize> = match change {
            ThreadChange::Appended(range) => range.clone().collect(),
            ThreadChange::Updated(ix) => vec![*ix],
            _ => return,
        };

        let diffs_to_sync: Vec<(String, Option<String>)> = {
            let root = self.thread.read(cx);
            let thread = self.viewed_thread(root);
            indices
                .into_iter()
                .filter_map(|ix| match thread.entries().get(ix) {
                    Some(ThreadEntry::ToolCall(tc)) => {
                        Some((tc.id.clone(), tc.combined_diff_patch()))
                    }
                    _ => None,
                })
                .collect()
        };

        for (tool_id, patch) in diffs_to_sync {
            let Some(patch_text) = patch else {
                self.diff_states.remove(&tool_id);
                continue;
            };
            if self
                .diff_states
                .get(&tool_id)
                .is_some_and(|(cached, _)| cached == &patch_text)
            {
                continue;
            }
            if let Ok(files) = DiffFile::parse(&patch_text)
                && !files.is_empty()
            {
                let entity = cx.new(|cx| DiffState::new(files, cx));
                self.diff_states.insert(tool_id, (patch_text, entity));
            } else {
                self.diff_states.remove(&tool_id);
            }
        }
    }

    fn sync_scroller(
        &mut self,
        change: ThreadChange,
        extra_remeasure: &[usize],
        expected_len: usize,
        cx: &mut Context<Self>,
    ) {
        self.scroller.update(cx, |scroller, cx| {
            let mut skip_range: Option<std::ops::Range<usize>> = None;
            match change {
                ThreadChange::None | ThreadChange::StateOnly => {}
                ThreadChange::Appended(range) => {
                    scroller.append(range.len(), cx);
                    skip_range = Some(range);
                }
                ThreadChange::Updated(ix) => {
                    if ix < scroller.item_count() {
                        scroller.remeasure_items(ix..ix + 1, cx);
                    }
                    skip_range = Some(ix..ix + 1);
                }
                ThreadChange::Reset => {
                    scroller.reset(expected_len, cx);
                    return;
                }
            }

            debug_assert_eq!(scroller.item_count(), expected_len);
            let count = scroller.item_count();
            for &ix in extra_remeasure {
                let already_covered = skip_range.as_ref().is_some_and(|r| r.contains(&ix));
                if ix < count && !already_covered {
                    scroller.remeasure_items(ix..ix + 1, cx);
                }
            }
        });
    }

    fn dispatch_prompt(
        &mut self,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.record_outgoing(
            "session/prompt",
            if skills.is_empty() {
                format!("{} chars, {} file(s)", content.len(), files.len())
            } else {
                format!(
                    "{} chars, {} file(s), {} skill(s): {}",
                    content.len(),
                    files.len(),
                    skills.len(),
                    skills.join(", ")
                )
            },
            cx,
        );
        let display_content = if skills.is_empty() {
            content.clone()
        } else {
            let prefix = skills
                .iter()
                .map(|s| format!("[skill: {s}]"))
                .collect::<Vec<_>>()
                .join(" ");
            if content.trim().is_empty() {
                prefix
            } else {
                format!("{prefix}\n{content}")
            }
        };
        let change = match self.request_tx.try_send(AgentRequest::Prompt {
            content,
            files: files.clone(),
            skills,
        }) {
            Ok(_) => self.thread.update(cx, |thread, cx| {
                let c = thread.push_user_message(display_content, files);
                cx.notify();
                c
            }),
            Err(e) => self.thread.update(cx, |thread, cx| {
                let c = thread.push_error(format!("Failed to send prompt: {e}"));
                cx.notify();
                c
            }),
        };
        let auto_changed = self
            .entry_view_state
            .sync_auto_expand_thought(self.thread.read(cx));
        let expected_len = self.thread.read(cx).entries().len();
        self.sync_scroller(change, &auto_changed, expected_len, cx);
    }

    fn apply_config_options(
        &mut self,
        options: Vec<ConfigOptionUi>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut active_select_ids = std::collections::HashSet::new();

        for opt in options {
            let ConfigOptionKindUi::Select {
                current_value,
                options: items,
            } = opt.kind
            else {
                continue;
            };
            active_select_ids.insert(opt.id.clone());

            let labels: Vec<SharedString> = items
                .iter()
                .map(|o| SharedString::from(o.name.clone()))
                .collect();
            let selected_ix = items
                .iter()
                .position(|o| o.value == current_value)
                .map(IndexPath::new);

            if let Some((select_state, _)) = self.config_selects.get(&opt.id) {
                select_state.update(cx, |state, cx| {
                    state.set_items(labels, window, cx);
                    state.set_selected_index(selected_ix, window, cx);
                });
            } else {
                let select_state =
                    cx.new(|cx| SelectState::new(labels, selected_ix, window, cx));
                let config_id = opt.id.clone();
                let sub = cx.subscribe_in(
                    &select_state,
                    window,
                    move |this, _entity, event: &SelectEvent<Vec<SharedString>>, _window, cx| {
                        if let SelectEvent::Confirm(Some(selected_name)) = event {
                            let matched_value = this
                                .thread
                                .read(cx)
                                .config_options()
                                .iter()
                                .find(|o| o.id == config_id)
                                .and_then(|o| match &o.kind {
                                    ConfigOptionKindUi::Select { options, .. } => options
                                        .iter()
                                        .find(|item| item.name == selected_name.as_ref())
                                        .map(|item| item.value.clone()),
                                    ConfigOptionKindUi::Boolean { .. } => None,
                                });
                            if let Some(value_id) = matched_value {
                                this.record_outgoing(
                                    "session/set_config_option",
                                    format!("{config_id}={value_id}"),
                                    cx,
                                );
                                let _ = this.request_tx.try_send(AgentRequest::SetConfigOption {
                                    config_id: config_id.clone(),
                                    value: ConfigOptionValueUi::Id(value_id),
                                });
                            }
                        }
                    },
                );
                self.config_selects.insert(opt.id, (select_state, sub));
            }
        }

        self.config_selects
            .retain(|id, _| active_select_ids.contains(id));
    }

    pub(crate) fn set_boolean_config_option(
        &mut self,
        config_id: String,
        value: bool,
        cx: &mut Context<Self>,
    ) {
        self.record_outgoing(
            "session/set_config_option",
            format!("{config_id}={value}"),
            cx,
        );
        let _ = self.request_tx.try_send(AgentRequest::SetConfigOption {
            config_id,
            value: ConfigOptionValueUi::Boolean(value),
        });
        cx.notify();
    }

    pub(crate) fn cancel_tool_call(&mut self, tool_call_id: String, cx: &mut Context<Self>) {
        self.record_outgoing("tool_call/cancel", tool_call_id.clone(), cx);
        let _ = self
            .request_tx
            .try_send(AgentRequest::CancelToolCall { tool_call_id });
        cx.notify();
    }

    pub(crate) fn cancel_terminal(&mut self, terminal_id: String, cx: &mut Context<Self>) {
        self.record_outgoing("terminal/cancel", terminal_id.clone(), cx);
        let _ = self
            .request_tx
            .try_send(AgentRequest::CancelTerminal { terminal_id });
        cx.notify();
    }

    /// Return the thread currently displayed in the transcript pane (either the root active
    /// session or an inspected child/descendant subagent session).
    pub(crate) fn viewed_thread<'a>(&self, root: &'a AcpThread) -> &'a AcpThread {
        self.viewed_subagent_id
            .as_deref()
            .and_then(|sid| root.find_thread(sid))
            .unwrap_or(root)
    }

    pub(crate) fn inspect_subagent(
        &mut self,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let next = session_id.filter(|sid| self.thread.read(cx).session_id() != Some(sid.as_str()));
        if self.viewed_subagent_id == next {
            return;
        }
        self.viewed_subagent_id = next;
        let len = self.viewed_thread(self.thread.read(cx)).entries().len();
        if len > 0 {
            self.sync_tool_diff_state(&ThreadChange::Appended(0..len), cx);
        }
        self.scroller.update(cx, |scroller, cx| {
            scroller.reset(len, cx);
        });
        cx.notify();
    }

    pub(crate) fn toggle_sidebar_tree_node(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.collapsed_subagent_nodes.remove(&session_id) {
            self.collapsed_subagent_nodes.insert(session_id);
        }
        cx.notify();
    }

    pub(crate) fn cancel_subagent(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        self.record_outgoing("session/cancel", format!("subagent {session_id}"), cx);
        let _ = self
            .request_tx
            .try_send(AgentRequest::CancelSubagent { session_id });
        cx.notify();
    }

    pub(crate) fn toggle_compaction(
        &mut self,
        entry_ix: usize,
        compaction_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.entry_view_state.toggle_compaction(compaction_id);
        self.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn open_file_location(
        &mut self,
        path: PathBuf,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        open_file_viewer_sheet(path, line, window, cx);
    }

    // ========================================================================
    // User Actions (Connection, Sessions, Composer, Overlays)
    // ========================================================================

    pub(crate) fn connect_agent(&mut self, cx: &mut Context<Self>) {
        let command = self.command_input.read(cx).value().trim().to_string();
        if command.is_empty() {
            self.last_error = Some("Enter an ACP v2 agent command to connect.".to_string());
            cx.notify();
            return;
        }
        self.active_profile_id = None;
        self.last_error = None;
        self.record_outgoing("connect", command.clone(), cx);
        let _ = self.request_tx.try_send(AgentRequest::Connect {
            target: AgentLaunchTarget::CommandLine(command),
            cwd: self.cwd.clone(),
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn connect_selected_profile(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected_profile_id.clone() else {
            return;
        };
        self.connect_profile_by_id(&id, cx);
    }

    pub(crate) fn connect_profile_by_id(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(profile) = self.agent_profiles.find(id).cloned() else {
            return;
        };
        match profile.to_launch_target() {
            Ok(target) => {
                self.selected_profile_id = Some(profile.id.clone());
                self.active_profile_id = Some(profile.id);
                self.last_error = None;
                self.record_outgoing("connect", target.display_label(), cx);
                let _ = self.request_tx.try_send(AgentRequest::Connect {
                    target,
                    cwd: self.cwd.clone(),
                    setup: self.session_setup.clone(),
                });
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn apply_profile_default_config_options(
        &mut self,
        options: &[ConfigOptionUi],
        cx: &mut Context<Self>,
    ) {
        let Some(profile_id) = self.active_profile_id.as_deref() else {
            return;
        };
        let Some(profile) = self.agent_profiles.find(profile_id) else {
            return;
        };
        if profile.default_config_options.is_empty() {
            return;
        }
        let defaults = profile.default_config_options.clone();
        for opt in options {
            let Some(saved_val) = defaults.get(&opt.id) else {
                continue;
            };
            match (&opt.kind, saved_val) {
                (
                    ConfigOptionKindUi::Select {
                        current_value,
                        options: items,
                    },
                    serde_json::Value::String(target_val),
                ) if target_val != current_value
                    && items.iter().any(|item| &item.value == target_val) =>
                {
                    self.record_outgoing(
                        "session/set_config_option",
                        format!("{}={target_val} (profile default)", opt.id),
                        cx,
                    );
                    let _ = self.request_tx.try_send(AgentRequest::SetConfigOption {
                        config_id: opt.id.clone(),
                        value: ConfigOptionValueUi::Id(target_val.clone()),
                    });
                }
                (
                    ConfigOptionKindUi::Boolean { current_value },
                    serde_json::Value::Bool(target_val),
                ) if target_val != current_value => {
                    self.record_outgoing(
                        "session/set_config_option",
                        format!("{}={target_val} (profile default)", opt.id),
                        cx,
                    );
                    let _ = self.request_tx.try_send(AgentRequest::SetConfigOption {
                        config_id: opt.id.clone(),
                        value: ConfigOptionValueUi::Boolean(*target_val),
                    });
                }
                _ => {}
            }
        }
    }

    pub(crate) fn save_active_config_as_profile_defaults(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.active_profile_id.clone() else {
            return;
        };
        let Some(mut profile) = self.agent_profiles.find(&profile_id).cloned() else {
            return;
        };
        let config_options = self.thread.read(cx).config_options().to_vec();
        let mut defaults = BTreeMap::new();
        for opt in config_options {
            match opt.kind {
                ConfigOptionKindUi::Select { current_value, .. } => {
                    defaults.insert(opt.id, serde_json::Value::String(current_value));
                }
                ConfigOptionKindUi::Boolean { current_value } => {
                    defaults.insert(opt.id, serde_json::Value::Bool(current_value));
                }
            }
        }
        profile.default_config_options = defaults;
        self.agent_profiles.upsert(profile);
        if let Err(err) = self.agent_profiles.save() {
            self.last_error = Some(format!("Failed to save profile defaults: {err}"));
        }
        cx.notify();
    }

    pub(crate) fn upsert_agent_profile(
        &mut self,
        profile: AgentProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let id = profile.id.clone();
        self.agent_profiles.upsert(profile);
        self.agent_profiles.save()?;
        self.selected_profile_id = Some(id);
        self.sync_profile_select(window, cx);
        cx.notify();
        Ok(())
    }

    pub(crate) fn ensure_registry_agent_profile(
        &mut self,
        agent: &RegistryAgent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<String> {
        if let Some(existing) = self.agent_profiles.find_by_registry_id(&agent.id) {
            return Ok(existing.id.clone());
        }
        let id = self.agent_profiles.unique_id_for_name(&agent.id);
        let profile = AgentProfile::registry(
            id.clone(),
            agent.name.clone(),
            agent.id.clone(),
            std::collections::BTreeMap::new(),
        );
        self.upsert_agent_profile(profile, window, cx)?;
        Ok(id)
    }

    pub(crate) fn delete_agent_profile(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        if self.agent_profiles.remove(id) {
            self.agent_profiles.save()?;
            if self.selected_profile_id.as_deref() == Some(id) {
                self.selected_profile_id = self
                    .agent_profiles
                    .default_profile()
                    .map(|p| p.id.clone());
            }
            self.sync_profile_select(window, cx);
            cx.notify();
        }
        Ok(())
    }

    pub(crate) fn set_default_agent_profile(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        self.agent_profiles.set_default(Some(id.clone()));
        self.agent_profiles.save()?;
        self.selected_profile_id = Some(id);
        self.sync_profile_select(window, cx);
        cx.notify();
        Ok(())
    }

    fn sync_profile_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let labels: Vec<SharedString> = self
            .agent_profiles
            .profiles()
            .iter()
            .map(|p| SharedString::from(p.name.clone()))
            .collect();
        let selected_ix = self.selected_profile_id.as_deref().and_then(|id| {
            self.agent_profiles
                .profiles()
                .iter()
                .position(|p| p.id == id)
                .map(IndexPath::new)
        });
        self.profile_select.update(cx, |state, cx| {
            state.set_items(labels, window, cx);
            state.set_selected_index(selected_ix, window, cx);
        });
    }

    pub(crate) fn open_agents_manager_sheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = cx.entity().clone();
        let config_path = self.agent_profiles.path().display().to_string();
        open_agents_manager_sheet(chat, config_path, window, cx);
    }

    pub(crate) fn open_session_setup_sheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = cx.entity().clone();
        let initial = self.session_setup.clone();
        open_session_setup_sheet(chat, initial, window, cx);
    }

    pub(crate) fn open_settings_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = cx.entity().clone();
        let chat_for_defaults = chat.clone();
        let connected_agent_name = match &self.connection_status {
            ConnectionStatus::Connected { agent_name, .. } => Some(agent_name.clone()),
            _ => None,
        };
        let can_save_agent_defaults = self.connection_status.is_connected()
            && self.active_profile_id.is_some()
            && !self.thread.read(cx).config_options().is_empty();
        let ctx = SettingsSheetContext {
            settings: self.settings_store.settings().clone(),
            settings_path: self.settings_store.path().display().to_string(),
            connected_agent_name,
            can_save_agent_defaults,
        };

        let on_save = Rc::new(move |new_settings: AppSettings, window: &mut Window, cx: &mut gpui_kit::App| {
            chat.update(cx, |this, cx| {
                this.apply_settings(new_settings, window, cx);
            });
        });

        let on_save_defaults = can_save_agent_defaults.then(|| {
            Rc::new(move |_window: &mut Window, cx: &mut gpui_kit::App| {
                chat_for_defaults.update(cx, |this, cx| {
                    this.save_active_config_as_profile_defaults(cx);
                });
            }) as Rc<dyn Fn(&mut Window, &mut gpui_kit::App)>
        });

        open_settings_sheet(ctx, on_save, on_save_defaults, window, cx);
    }

    pub(crate) fn apply_settings(
        &mut self,
        new_settings: AppSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_open = new_settings.sidebar_open;
        let show_archived_changed =
            self.session_list.show_archived() != new_settings.show_archived_sessions;
        self.session_list
            .set_show_archived(new_settings.show_archived_sessions);
        match new_settings.theme {
            ThemePreference::Light => change_color_mode(ThemeMode::Light, window, cx),
            ThemePreference::Dark => change_color_mode(ThemeMode::Dark, window, cx),
            ThemePreference::System => {}
        }
        self.session_setup.additional_directories =
            new_settings.default_additional_directories.clone();
        self.session_setup.system_prompt = new_settings.default_system_prompt.clone();

        *self.settings_store.settings_mut() = new_settings;
        if let Err(err) = self.settings_store.save() {
            self.last_error = Some(format!("Failed to save settings: {err}"));
        }
        if show_archived_changed && self.connection_status.is_connected() {
            self.refresh_sessions(cx);
        }
        cx.notify();
    }

    pub(crate) fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = cx.entity().clone();
        let thread = self.thread.read(cx);
        let snapshot = PaletteSnapshot {
            is_connected: self.connection_status.is_connected(),
            can_fork: thread.capabilities().can_fork_session,
            is_dark_mode: cx.theme().mode.is_dark(),
            sidebar_open: self.sidebar_open,
            profiles: self
                .agent_profiles
                .profiles()
                .iter()
                .map(|p| (p.id.clone(), p.name.clone(), p.display_command()))
                .collect(),
            sessions: self
                .session_list
                .sessions()
                .iter()
                .map(|s| (s.session_id.clone(), s.display_title()))
                .collect(),
            slash_commands: thread
                .available_commands()
                .iter()
                .filter(|c| !c.is_skill)
                .map(|c| (c.name.clone(), c.description.clone()))
                .collect(),
            skills: thread
                .available_commands()
                .iter()
                .filter(|c| c.is_skill)
                .map(|c| (c.name.clone(), c.description.clone()))
                .collect(),
        };

        let on_action = Rc::new(
            move |action: PaletteAction, window: &mut Window, cx: &mut gpui_kit::App| {
                chat.update(cx, |this, cx| {
                    this.handle_palette_action(action, window, cx);
                });
            },
        );
        open_command_palette(snapshot, on_action, window, cx);
    }

    pub(crate) fn handle_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PaletteAction::ConnectProfile(id) => self.connect_profile_by_id(&id, cx),
            PaletteAction::ResumeSession(sid) => {
                if let Some(summary) = self
                    .session_list
                    .sessions()
                    .iter()
                    .find(|s| s.session_id == sid)
                    .cloned()
                {
                    self.resume_session(summary, cx);
                }
            }
            PaletteAction::NewSession => {
                if self.connection_status.is_connected() {
                    self.record_outgoing("session/new", "", cx);
                    let _ = self.request_tx.try_send(AgentRequest::NewSession {
                        setup: self.session_setup.clone(),
                    });
                    cx.notify();
                }
            }
            PaletteAction::ForkSession => {
                if let Some(sid) = self.connection_status.active_session_id().map(str::to_string) {
                    self.fork_session(sid, cx);
                }
            }
            PaletteAction::RunSlashCommand(name) => {
                self.insert_slash_command(&name, window, cx);
            }
            PaletteAction::AttachSkill(name) => {
                self.attach_skill(name, cx);
            }
            PaletteAction::ToggleThemeMode => {
                let new_mode = if cx.theme().mode.is_dark() {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                };
                self.set_theme_mode(new_mode, window, cx);
            }
            PaletteAction::ToggleSidebar => {
                self.sidebar_open = !self.sidebar_open;
                self.settings_store.settings_mut().sidebar_open = self.sidebar_open;
                let _ = self.settings_store.save();
                cx.notify();
            }
            PaletteAction::OpenAgentsManager => self.open_agents_manager_sheet(window, cx),
            PaletteAction::OpenSessionSetup => self.open_session_setup_sheet(window, cx),
            PaletteAction::OpenSettings => self.open_settings_sheet(window, cx),
            PaletteAction::OpenDebugLog => self.open_debug_log_sheet(window, cx),
            PaletteAction::SelectCwd => self.prompt_select_cwd(cx),
        }
    }

    pub(crate) fn set_session_setup(
        &mut self,
        setup: SessionSetupOptions,
        start_new_session: bool,
        cx: &mut Context<Self>,
    ) {
        self.settings_store
            .settings_mut()
            .default_additional_directories = setup.additional_directories.clone();
        self.settings_store.settings_mut().default_system_prompt = setup.system_prompt.clone();
        let _ = self.settings_store.save();

        self.session_setup = setup;
        if start_new_session && self.connection_status.is_connected() {
            self.record_outgoing("session/new", "updated setup", cx);
            let _ = self.request_tx.try_send(AgentRequest::NewSession {
                setup: self.session_setup.clone(),
            });
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let is_cmd_or_ctrl = event.keystroke.modifiers.platform || event.keystroke.modifiers.control;
        if is_cmd_or_ctrl && event.keystroke.key.eq_ignore_ascii_case("k") {
            self.open_command_palette(window, cx);
            return;
        }
        if event.keystroke.key == "escape" {
            if self.renaming_session_id.is_some() {
                self.cancel_rename_session(cx);
            } else if !active_slash_matches(self, cx).is_empty() {
                self.slash_autocomplete_dismissed = true;
                cx.notify();
            } else if self.connection_status.is_connected() && self.thread.read(cx).is_running() {
                self.cancel_turn(cx);
            }
        }
    }

    fn prompt_select_cwd(&mut self, cx: &mut Context<Self>) {
        let options = PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select working directory".into()),
        };

        let paths_receiver = cx.prompt_for_paths(options);

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths_receiver.await
                && let Some(dir) = paths.into_iter().next()
            {
                cx.update(|cx| {
                    let _ = this.update(cx, |chat, cx| {
                        chat.cwd = dir.clone();
                        chat.settings_store.settings_mut().last_cwd = Some(dir);
                        let _ = chat.settings_store.save();
                        if chat.connection_status.is_connected() {
                            chat.refresh_sessions(cx);
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    pub(crate) fn on_select_cwd(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt_select_cwd(cx);
    }

    pub(crate) fn on_connect_click(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.connection_status.is_connected()
            || self.connection_status.is_connecting()
            || self.connection_status.is_auth_required()
        {
            self.record_outgoing("disconnect", "user requested", cx);
            let _ = self.request_tx.try_send(AgentRequest::Disconnect);
        } else {
            self.connect_agent(cx);
        }
    }

    fn on_logout_click(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.connection_status.can_logout() {
            self.record_outgoing("auth/logout", "", cx);
            let _ = self.request_tx.try_send(AgentRequest::Logout);
            cx.notify();
        }
    }

    pub(crate) fn on_retry_session(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.record_outgoing("retry_session", "", cx);
        let _ = self.request_tx.try_send(AgentRequest::RetrySession);
        cx.notify();
    }

    pub(crate) fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        if !self.message_queue.is_empty() {
            self.message_queue.pause();
        }
        self.record_outgoing("session/cancel", "", cx);
        let _ = self.request_tx.try_send(AgentRequest::Cancel);
        cx.notify();
    }

    pub(crate) fn on_cancel_turn(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_turn(cx);
    }

    pub(crate) fn submit_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }

        let mut text = self.text_input.read(cx).text().to_string();
        let mut skills = std::mem::take(&mut self.selected_skills);

        // If the user typed `/skill-name ...` where `skill-name` matches an agent-advertised
        // ACP Agent Skill, promote it to a structured `SkillReference` content block.
        if let Some(after_slash) = text.trim_start().strip_prefix('/') {
            let token_end = after_slash
                .find(char::is_whitespace)
                .unwrap_or(after_slash.len());
            let token = &after_slash[..token_end];
            let matched_skill = self
                .thread
                .read(cx)
                .available_commands()
                .iter()
                .find(|c| c.is_skill && c.name.eq_ignore_ascii_case(token))
                .map(|c| c.name.clone());
            if let Some(skill_name) = matched_skill {
                if !skills.iter().any(|s| s == &skill_name) {
                    skills.push(skill_name);
                }
                text = after_slash[token_end..].trim_start().to_string();
            }
        }

        if text.trim().is_empty() && skills.is_empty() {
            return;
        }

        let files = std::mem::take(&mut self.attached_files);
        let is_running = self.thread.read(cx).is_running();

        if is_running {
            self.message_queue.enqueue(text, files, skills);
        } else {
            self.dispatch_prompt(text, files, skills, cx);
        }

        self.slash_autocomplete_dismissed = false;
        self.text_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    pub(crate) fn on_submit_prompt(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_prompt(window, cx);
    }

    pub(crate) fn select_available_command(
        &mut self,
        cmd: &SlashCommandUi,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if cmd.is_skill {
            self.attach_skill(cmd.name.clone(), cx);
            let current = self.text_input.read(cx).text().to_string();
            let trimmed = current.trim_start();
            if trimmed.starts_with('/') && !trimmed.chars().any(char::is_whitespace) {
                self.text_input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                });
            }
            self.slash_autocomplete_dismissed = false;
            cx.notify();
        } else {
            self.insert_slash_command(&cmd.name, window, cx);
        }
    }

    pub(crate) fn attach_skill(&mut self, name: String, cx: &mut Context<Self>) {
        if !name.trim().is_empty() && !self.selected_skills.iter().any(|s| s == &name) {
            self.selected_skills.push(name);
            cx.notify();
        }
    }

    pub(crate) fn remove_selected_skill(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.selected_skills.len() {
            self.selected_skills.remove(index);
            cx.notify();
        }
    }

    pub(crate) fn insert_slash_command(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.text_input.read(cx).text().to_string();
        let trimmed = current.trim_start();
        let next = if trimmed.is_empty() || (trimmed.starts_with('/') && !trimmed.contains(' ')) {
            format!("/{name} ")
        } else {
            format!("/{name} {trimmed}")
        };
        self.slash_autocomplete_dismissed = true;
        self.text_input.update(cx, |input, cx| {
            input.set_value(&next, window, cx);
        });
        cx.notify();
    }

    pub(crate) fn send_queued_now(&mut self, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        let is_running = self.thread.read(cx).is_running();
        if let Some(queued) = self.message_queue.request_send_front_now(is_running) {
            self.dispatch_prompt(queued.content, queued.files, queued.skills, cx);
        } else if is_running {
            let _ = self.request_tx.try_send(AgentRequest::Cancel);
        }
        cx.notify();
    }

    pub(crate) fn toggle_queue_paused(&mut self, cx: &mut Context<Self>) {
        if self.message_queue.is_paused() {
            self.message_queue.resume();
            if self.connection_status.is_connected()
                && !self.thread.read(cx).is_running()
                && let Some(queued) = self.message_queue.on_turn_idle()
            {
                self.dispatch_prompt(queued.content, queued.files, queued.skills, cx);
            }
        } else {
            self.message_queue.pause();
        }
        cx.notify();
    }

    pub(crate) fn remove_queued_message(&mut self, id: QueueEntryId, cx: &mut Context<Self>) {
        self.message_queue.remove(id);
        cx.notify();
    }

    pub(crate) fn respond_permission(
        &mut self,
        request_id: u64,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        self.thread.update(cx, |thread, cx| {
            thread.resolve_permission(request_id);
            cx.notify();
        });
        let _ = self.request_tx.try_send(AgentRequest::RespondPermission {
            request_id,
            decision,
        });
        cx.notify();
    }

    pub(crate) fn toggle_tool_call(
        &mut self,
        entry_ix: usize,
        tool_call_id: &str,
        default_open: bool,
        cx: &mut Context<Self>,
    ) {
        self.entry_view_state
            .toggle_tool_call(tool_call_id, default_open);
        self.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn toggle_thinking_block(
        &mut self,
        entry_ix: usize,
        chunk_ix: usize,
        cx: &mut Context<Self>,
    ) {
        self.entry_view_state
            .toggle_thinking_block((entry_ix, chunk_ix));
        self.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn open_debug_log_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        open_debug_log_sheet(self, window, cx);
    }

    pub fn toggle_sidebar(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.settings_store.settings_mut().sidebar_open = self.sidebar_open;
        let _ = self.settings_store.save();
        cx.notify();
    }

    fn set_theme_mode(&mut self, new_mode: ThemeMode, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_store.settings_mut().theme = if new_mode.is_dark() {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        let _ = self.settings_store.save();
        change_color_mode(new_mode, window, cx);
    }

    pub fn change_mode(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let new_mode = if cx.theme().mode.is_dark() {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        self.set_theme_mode(new_mode, window, cx);
    }

    pub fn new_session(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        self.record_outgoing("session/new", "", cx);
        let _ = self.request_tx.try_send(AgentRequest::NewSession {
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        let filter_cwd = self.session_list.filter_cwd();
        let show_archived = self.session_list.show_archived();
        self.session_list.set_loading(true);
        self.record_outgoing(
            "session/list",
            if filter_cwd { "cwd" } else { "all" },
            cx,
        );
        let _ = self.request_tx.try_send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: None,
            show_archived,
        });
        cx.notify();
    }

    pub(crate) fn load_more_sessions(&mut self, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        let Some(cursor) = self.session_list.next_cursor().map(str::to_string) else {
            return;
        };
        let filter_cwd = self.session_list.filter_cwd();
        let show_archived = self.session_list.show_archived();
        self.session_list.set_loading(true);
        self.record_outgoing("session/list", "next page", cx);
        let _ = self.request_tx.try_send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: Some(cursor),
            show_archived,
        });
        cx.notify();
    }

    pub(crate) fn toggle_session_cwd_filter(&mut self, cx: &mut Context<Self>) {
        let next = !self.session_list.filter_cwd();
        self.session_list.set_filter_cwd(next);
        self.refresh_sessions(cx);
    }

    pub(crate) fn toggle_show_archived_sessions(&mut self, cx: &mut Context<Self>) {
        let next = !self.session_list.show_archived();
        self.session_list.set_show_archived(next);
        self.settings_store.settings_mut().show_archived_sessions = next;
        let _ = self.settings_store.save();
        self.refresh_sessions(cx);
    }

    pub(crate) fn resume_session(&mut self, session: SessionSummary, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        if self.connection_status.active_session_id() == Some(session.session_id.as_str()) {
            if self.viewed_subagent_id.is_some() {
                self.inspect_subagent(None, cx);
            }
            return;
        }
        self.record_outgoing("session/resume", session.session_id.clone(), cx);
        let _ = self.request_tx.try_send(AgentRequest::ResumeSession {
            session_id: session.session_id,
            cwd: session.cwd,
            title: session.title,
            cursor: None,
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn fork_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        let cursor_id = if self.connection_status.active_session_id() == Some(session_id.as_str()) {
            self.thread.read(cx).replay_cursor().map(str::to_string)
        } else {
            None
        };
        let cwd = self
            .session_list
            .sessions()
            .iter()
            .find(|s| s.session_id == session_id)
            .map(|s| s.cwd.clone());
        self.record_outgoing("session/fork", session_id.clone(), cx);
        let _ = self.request_tx.try_send(AgentRequest::ForkSession {
            session_id,
            cwd,
            cursor_id,
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn start_rename_session(
        &mut self,
        session_id: String,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.renaming_session_id = Some(session_id);
        self.rename_session_input.update(cx, |input, cx| {
            input.set_value(current_title, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn commit_rename_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.renaming_session_id.take() else {
            return;
        };
        let title = self
            .rename_session_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        self.rename_session_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        if title.is_empty() || !self.connection_status.is_connected() {
            cx.notify();
            return;
        }
        self.record_outgoing("session/set_title", format!("{session_id} -> {title}"), cx);
        let _ = self
            .request_tx
            .try_send(AgentRequest::SetSessionTitle { session_id, title });
        cx.notify();
    }

    pub(crate) fn cancel_rename_session(&mut self, cx: &mut Context<Self>) {
        self.renaming_session_id = None;
        cx.notify();
    }

    pub(crate) fn archive_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        self.record_outgoing("session/archive", session_id.clone(), cx);
        let _ = self
            .request_tx
            .try_send(AgentRequest::ArchiveSession { session_id });
        cx.notify();
    }

    pub(crate) fn unarchive_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        self.record_outgoing("session/unarchive", session_id.clone(), cx);
        let _ = self
            .request_tx
            .try_send(AgentRequest::UnarchiveSession { session_id });
        cx.notify();
    }

    pub(crate) fn submit_prompt_suggestion(&mut self, prompt: String, cx: &mut Context<Self>) {
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() || !self.connection_status.is_connected() {
            return;
        }
        if self.thread.read(cx).is_running() {
            self.message_queue.enqueue(trimmed, Vec::new(), Vec::new());
            cx.notify();
        } else {
            self.dispatch_prompt(trimmed, Vec::new(), Vec::new(), cx);
            cx.notify();
        }
    }

    pub(crate) fn delete_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        self.record_outgoing("session/delete", session_id.clone(), cx);
        let _ = self
            .request_tx
            .try_send(AgentRequest::DeleteSession { session_id });
        cx.notify();
    }

    pub(crate) fn attachment_label(&self) -> String {
        match self.attached_files.len() {
            0 => "Attach file".to_string(),
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        }
    }

    pub(crate) fn on_attach_file(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let options = PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Select files to attach".into()),
        };

        let paths_receiver = cx.prompt_for_paths(options);

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths_receiver.await {
                cx.update(|cx| {
                    let _ = this.update(cx, |chat, cx| {
                        chat.attached_files.extend(paths);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    pub(crate) fn remove_attached_file(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.attached_files.len() {
            self.attached_files.remove(index);
            cx.notify();
        }
    }
}

fn summarize_subagent_event(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentMessageChunk { .. } => "agent_message_chunk",
        AgentEvent::AgentMessagePatch { .. } => "agent_message",
        AgentEvent::AgentThoughtChunk { .. } => "agent_thought_chunk",
        AgentEvent::AgentThoughtPatch { .. } => "agent_thought",
        AgentEvent::ToolCallUpdate { .. } => "tool_call_update",
        AgentEvent::ToolCallContentChunk { .. } => "tool_call_content_chunk",
        AgentEvent::TerminalUpdated { .. } => "terminal_update",
        AgentEvent::TerminalOutputChunk { .. } => "terminal_output_chunk",
        AgentEvent::SessionState(_) => "state_update",
        AgentEvent::SubagentUpdated { .. } => "subagent_update",
        AgentEvent::SessionMessagePatch { .. } => "session_message",
        AgentEvent::SessionMessageChunk { .. } => "session_message_chunk",
        AgentEvent::UsageUpdated { .. } => "usage_update",
        AgentEvent::PlanUpdated(_) => "plan_update",
        AgentEvent::PlanRemoved { .. } => "plan_removed",
        AgentEvent::Notice(_) => "notice",
        _ => "update",
    }
}

impl Render for ChatAI {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items_len = self.viewed_thread(self.thread.read(cx)).entries().len();
        let is_connected = self.connection_status.is_connected();
        let is_auth_required = self.connection_status.is_auth_required();
        let can_logout = self.connection_status.can_logout();

        let cwd_label = self
            .cwd
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| self.cwd.display().to_string());
        let cwd_tooltip = format!("Working directory: {} (click to change)", self.cwd.display());

        let title_text = match &self.connection_status {
            ConnectionStatus::Disconnected => "ChatAI (ACP v2)".to_string(),
            ConnectionStatus::Connecting(cmd) => format!("Connecting: {cmd}..."),
            ConnectionStatus::AuthRequired {
                agent_name,
                agent_version,
                ..
            } => match agent_version {
                Some(ver) => format!("{agent_name} v{ver} (Sign in required)"),
                None => format!("{agent_name} (Sign in required)"),
            },
            ConnectionStatus::Connected {
                agent_name,
                agent_version,
                ..
            } => {
                let base = match agent_version {
                    Some(ver) => format!("{agent_name} v{ver}"),
                    None => agent_name.clone(),
                };
                match self.thread.read(cx).title() {
                    Some(t) if !t.trim().is_empty() => format!("{base} — {t}"),
                    _ => base,
                }
            }
        };

        let sidebar_toggle = Button::new("toggle-sidebar")
            .icon(Icon::new(if self.sidebar_open {
                IconName::PanelLeftClose
            } else {
                IconName::PanelLeftOpen
            }))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip(if self.sidebar_open {
                "Hide sessions sidebar"
            } else {
                "Show sessions sidebar"
            })
            .on_click(cx.listener(Self::toggle_sidebar));

        let theme_toggle = Button::new("theme-mode")
            .map(|this| {
                if cx.theme().mode.is_dark() {
                    this.icon(Icon::empty().path("icons/sun.svg"))
                } else {
                    this.icon(Icon::empty().path("icons/moon.svg"))
                }
            })
            .small()
            .tooltip("Change mode")
            .ghost()
            .cursor_pointer()
            .on_click(cx.listener(Self::change_mode));

        let new_session_btn = Button::new("new-session")
            .icon(Icon::empty().path("icons/square-pen.svg"))
            .tooltip("New ACP session")
            .small()
            .ghost()
            .cursor_pointer()
            .on_click(cx.listener(Self::new_session));

        let logout_btn = Button::new("logout-agent")
            .small()
            .outline()
            .cursor_pointer()
            .label("Sign out")
            .on_click(cx.listener(Self::on_logout_click));

        let disconnect_btn = Button::new("disconnect-agent")
            .small()
            .outline()
            .cursor_pointer()
            .label("Disconnect")
            .on_click(cx.listener(Self::on_connect_click));

        let palette_btn = Button::new("open-command-palette")
            .icon(Icon::new(IconName::Search))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip("Command Palette (Cmd+K / Ctrl+K)")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_command_palette(window, cx);
            }));

        let cwd_btn = Button::new("select-cwd")
            .icon(Icon::new(IconName::Folder))
            .small()
            .outline()
            .cursor_pointer()
            .label(cwd_label)
            .tooltip(cwd_tooltip)
            .on_click(cx.listener(Self::on_select_cwd));

        let setup_btn = Button::new("open-session-setup")
            .icon(Icon::new(IconName::FolderOpen))
            .small()
            .outline()
            .cursor_pointer()
            .label("Context")
            .tooltip("Configure additional directories, system prompt & MCP servers")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_session_setup_sheet(window, cx);
            }));

        let agents_btn = Button::new("open-agents-manager")
            .icon(Icon::new(IconName::Bot))
            .small()
            .outline()
            .cursor_pointer()
            .label("Agents")
            .tooltip("Manage saved ACP agents & browse ACP Registry")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_agents_manager_sheet(window, cx);
            }));

        let settings_btn = Button::new("open-settings")
            .icon(Icon::new(IconName::Settings))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip("Application settings")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings_sheet(window, cx);
            }));

        let header = TitleBar::new().child(
            h_flex()
                .w_full()
                .py_1()
                .pr_1()
                .justify_between()
                .items_center()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(sidebar_toggle)
                        .child(Label::new(title_text).id("header-title")),
                )
                .child(
                    div()
                        .pr(px(5.0))
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(palette_btn)
                        .child(cwd_btn)
                        .child(setup_btn)
                        .child(agents_btn)
                        .when(is_connected, |d| d.child(new_session_btn))
                        .when(can_logout, |d| d.child(logout_btn))
                        .when(is_connected || is_auth_required, |d| {
                            d.child(disconnect_btn)
                        })
                        .child(settings_btn)
                        .child(theme_toggle),
                ),
        );

        let connect_bar = render_connect_bar(self, cx);

        let sidebar = self
            .sidebar_open
            .then(|| render_sessions_sidebar(self, cx));
        let empty_content = render_empty_state(self, cx);
        let auth_card = render_auth_card(self, cx);
        let permission_bar = render_permission_bar(self, cx);
        let elicitation_card = render_elicitation_card(self, cx);
        let plan_bar = render_plan_bar(self, cx);
        let queue_bar = render_message_queue_bar(self, cx);
        let composer = render_composer(self, cx);
        let status_bar = render_status_bar(self, cx);

        let subagent_chrome = self.viewed_subagent_id.as_ref().map(|sub_sid| {
            let root = self.thread.read(cx);
            let crumbs = root.breadcrumb_path(sub_sid).unwrap_or_else(|| {
                vec![
                    (String::new(), "Main session".to_string()),
                    (sub_sid.clone(), sub_sid.clone()),
                ]
            });
            let parent_sub_id = root.find_parent_subagent_id(sub_sid);
            let viewed = self.viewed_thread(root);
            let is_running = viewed.is_running();
            let requires_action = viewed.requires_action();
            let can_cancel = viewed.can_cancel();
            let description = viewed.description().map(str::to_string);
            let cancel_sid = sub_sid.clone();

            let mut crumb_row = h_flex().items_center().gap_1().flex_wrap().min_w_0();
            let last_ix = crumbs.len().saturating_sub(1);
            for (ix, (cid, label)) in crumbs.into_iter().enumerate() {
                if ix > 0 {
                    crumb_row = crumb_row.child(
                        Icon::new(IconName::ChevronRight)
                            .xsmall()
                            .text_color(cx.theme().muted_foreground),
                    );
                }
                if ix == last_ix {
                    crumb_row = crumb_row.child(
                        Label::new(label)
                            .id(("subagent-crumb-active", ix))
                            .text_xs(),
                    );
                } else {
                    let target = if ix == 0 { None } else { Some(cid) };
                    crumb_row = crumb_row.child(
                        Button::new(SharedString::from(format!("subagent-crumb-{ix}")))
                            .xsmall()
                            .outline()
                            .cursor_pointer()
                            .label(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.inspect_subagent(target.clone(), cx);
                            })),
                    );
                }
            }

            let status_tag = if requires_action {
                Tag::warning().outline().xsmall().child("Needs action")
            } else if is_running {
                Tag::info().outline().xsmall().child("Running")
            } else {
                Tag::secondary().outline().xsmall().child("Idle")
            };

            let back_target = parent_sub_id.clone();
            let header_bar = div()
                .id("subagent-breadcrumb-bar")
                .mb_2()
                .px_3()
                .py_2()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary)
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .min_w_0()
                                .child(
                                    Button::new("subagent-back-to-parent")
                                        .xsmall()
                                        .outline()
                                        .cursor_pointer()
                                        .icon(Icon::new(IconName::ArrowLeft))
                                        .label("Back")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.inspect_subagent(back_target.clone(), cx);
                                        })),
                                )
                                .when(is_running && !requires_action, |r| {
                                    r.child(Spinner::new().xsmall())
                                })
                                .child(crumb_row)
                                .child(status_tag),
                        )
                        .when(can_cancel && is_running, |r| {
                            r.child(
                                Button::new("subagent-view-cancel")
                                    .xsmall()
                                    .danger()
                                    .cursor_pointer()
                                    .label("Cancel subagent")
                                    .tooltip("Cancel this subagent's current work (session/cancel)")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_subagent(cancel_sid.clone(), cx);
                                    })),
                            )
                        }),
                )
                .when_some(description.filter(|d| !d.trim().is_empty()), |d, desc| {
                    d.child(
                        Label::new(desc)
                            .id("subagent-view-desc")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                });

            let footer_back = parent_sub_id;
            let readonly_footer = div()
                .id("subagent-readonly-footer")
                .px_3()
                .py_2()
                .rounded_xl()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary)
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(Icon::new(IconName::Bot).xsmall())
                        .child(
                            Label::new(
                                "Inspecting subagent session (read-only) — prompts are sent to the parent session.",
                            )
                            .id("subagent-readonly-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                        ),
                )
                .child(
                    Button::new("subagent-return-parent")
                        .xsmall()
                        .outline()
                        .cursor_pointer()
                        .label("Return to parent")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.inspect_subagent(footer_back.clone(), cx);
                        })),
                );

            (header_bar, readonly_footer)
        });

        let (subagent_header, subagent_footer) = match subagent_chrome {
            Some((h, f)) => (Some(h), Some(f)),
            None => (None, None),
        };

        let main_pane = div()
            .p_2()
            .v_flex()
            .flex_grow(1.0)
            .min_w_0()
            .h_full()
            .when(!is_connected && !is_auth_required, |d| d.child(connect_bar))
            .when_some(subagent_header, |d, bar| d.child(bar))
            .when(items_len == 0, |d| d.child(empty_content))
            .when(items_len > 0, |d| {
                d.child(
                    div().p_2().flex_grow(1.0).size_full().flex().child(
                        MessageScroller::new(
                            "chat-scroller",
                            self.scroller.clone(),
                            cx.processor(|this, ix, _window, cx| render_entry(this, ix, cx)),
                        )
                        .with_bottom_fade(cx.theme().background)
                        .size_full(),
                    ),
                )
            })
            .when_some(self.last_error.clone(), |d, err| {
                d.child(div().mb_2().child(Alert::error("acp-error", err)))
            })
            .when_some(auth_card, |d, card| d.child(card))
            .when_some(permission_bar, |d, bar| d.child(bar))
            .when_some(elicitation_card, |d, card| d.child(card))
            .when_some(plan_bar, |d, bar| d.child(bar))
            .when_some(queue_bar, |d, bar| d.child(bar))
            .when_some(subagent_footer, |d, footer| d.child(footer))
            .when(self.viewed_subagent_id.is_none(), |d| d.child(composer));

        div()
            .v_flex()
            .size_full()
            .on_key_down(cx.listener(Self::on_key_down))
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_grow(1.0)
                    .min_h_0()
                    .w_full()
                    .when_some(sidebar, |d, sb| d.child(sb))
                    .child(main_pane),
            )
            .child(status_bar)
    }
}

#[cfg(test)]
mod ui_tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use async_channel::unbounded;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Bounds, TestAppContext, WindowBounds, WindowOptions, px, size};

    use super::ChatAI;
    use crate::services::agent::{
        AcpLaunchConfig, AgentEvent, AgentLaunchTarget, AgentProfile, AgentProfileStore,
        AgentRequest, ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi, CostInfo,
        FieldPatch, PlanContentUi, PlanItemStatus, PlanItemUi, PlanSnapshot,
        PromptCapabilitiesInfo, SessionCapabilitiesInfo, SessionSummary, SlashCommandUi,
        ToolCallLocationUi,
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
                                title: Some("Current Session".into()),
                                updated_at: None,
                                archived: false,
                            },
                            SessionSummary {
                                session_id: "s-older".into(),
                                cwd: PathBuf::from("/workspace"),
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
                value: ConfigOptionValueUi::Boolean(true)
            } if config_id == "thinking"
        ));
        assert!(matches!(
            req_rx.try_recv().unwrap(),
            AgentRequest::CancelToolCall { tool_call_id } if tool_call_id == "tc-1"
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
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "chatai-ui-test-agents-{}",
            std::process::id()
        ));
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

            // Verify connect bar shows profile connect button & cwd picker is visible
            assert!(window.find("connect-profile").visible());
            assert!(window.find("select-cwd").visible());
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
            cx.set_reduce_motion(true);
        });

        let (req_tx, req_rx) = unbounded::<AgentRequest>();
        let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
        let tmp_cfg = std::env::temp_dir().join(format!(
            "chatai-ui-test-m3-{}.json",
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

        // 1x1 transparent PNG
        const ONE_BY_ONE_PNG_B64: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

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
                this.text_input.update(cx, |input, cx| {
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
            let composer_val = chat.read(cx).text_input.read(cx).text().to_string();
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
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "chatai-ui-test-registry-{}",
            std::process::id()
        ));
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
            cx.set_reduce_motion(true);
        });

        let dir = std::env::temp_dir().join(format!(
            "chatai-ui-test-ext-{}",
            std::process::id()
        ));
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
                let mut profile = AgentProfile::custom(
                    "demo",
                    "Demo Agent",
                    "demo-acp",
                    vec![],
                    BTreeMap::new(),
                );
                profile
                    .default_config_options
                    .insert("thinking".into(), serde_json::Value::Bool(true));
                this.upsert_agent_profile(profile, window, cx).unwrap();
                this.active_profile_id = Some("demo".into());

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
                                title: Some("First Session".into()),
                                updated_at: None,
                                archived: false,
                            },
                            SessionSummary {
                                session_id: "s-2".into(),
                                cwd: PathBuf::from("/workspace"),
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
                value: ConfigOptionValueUi::Boolean(true)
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

        // Verify persisted settings.json on disk
        let reloaded_settings = AppSettingsStore::load_from(settings_path);
        assert_eq!(reloaded_settings.settings().theme, ThemePreference::Dark);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn renders_live_agent_terminal_and_dispatches_cancel(cx: &mut TestAppContext) {
        use crate::services::agent::{TerminalExitInfo, ToolCallBlock};

        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let (req_tx, req_rx) = unbounded::<AgentRequest>();
        let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
        let tmp_cfg = std::env::temp_dir().join(format!(
            "chatai-ui-test-term-{}.json",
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

            // Once exited, Cancel button disappears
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
            window.render_frame(cx);
            assert!(window.try_find("tool-0-term-0-cancel").is_none());
        })
        .unwrap();

        assert!(matches!(
            req_rx.try_recv().unwrap(),
            AgentRequest::CancelTerminal { terminal_id } if terminal_id == "term-99"
        ));
    }

    #[gpui_kit::test]
    fn attaches_agent_skills_and_dispatches_skill_references(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });

        let (req_tx, req_rx) = unbounded::<AgentRequest>();
        let (_ev_tx, ev_rx) = unbounded::<AgentEvent>();
        let tmp_cfg = std::env::temp_dir().join(format!(
            "chatai-ui-test-skills-{}.json",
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
            assert_eq!(chat.read(cx).selected_skills, vec!["pdf-processing"]);

            // Typing `/code` opens autocomplete, and clicking attaches the second skill
            chat.update(cx, |this, cx| {
                this.text_input.update(cx, |input, cx| {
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
                chat.read(cx).selected_skills,
                vec!["pdf-processing", "code-review"]
            );

            // Enter prompt text and click send -> emits Prompt with both skills
            chat.update(cx, |this, cx| {
                this.text_input.update(cx, |input, cx| {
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
            assert!(chat.read(cx).selected_skills.is_empty());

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
}
