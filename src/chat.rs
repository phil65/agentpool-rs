use std::collections::HashMap;
use std::path::PathBuf;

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
        SessionActivity, SessionSetupOptions, SessionSummary,
    },
    theme::change_color_mode,
    thread::{
        AcpThread, DebugDirection, DebugLog, MessageQueue, QueueEntryId, SessionListState,
        ThreadChange, ThreadEntry,
    },
    ui::{
        EntryViewState,
        agents::{open_agents_manager_sheet, render_connect_bar},
        composer::{active_slash_matches, render_composer},
        elicitation::{create_elicitation_questionnaire, submission_to_values},
        file_viewer::open_file_viewer_sheet,
        overlays::{
            open_debug_log_sheet, render_auth_card, render_elicitation_card,
            render_message_queue_bar, render_permission_bar, render_plan_bar,
        },
        session_setup::open_session_setup_sheet,
        sidebar::render_sessions_sidebar,
        status_bar::render_status_bar,
        transcript::{render_empty_state, render_entry},
    },
};

pub struct ChatAI {
    pub(crate) command_input: Entity<InputState>,
    pub(crate) profile_select: Entity<SelectState<Vec<SharedString>>>,
    pub(crate) agent_profiles: AgentProfileStore,
    pub(crate) registry_cache: Option<RegistryIndex>,
    pub(crate) selected_profile_id: Option<String>,
    pub(crate) session_setup: SessionSetupOptions,
    pub(crate) slash_autocomplete_dismissed: bool,
    pub(crate) text_input: Entity<TextareaState>,
    pub(crate) thread: Entity<AcpThread>,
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
        let launch_config = AcpLaunchConfig::from_env();
        let agent_profiles = AgentProfileStore::load_default();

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
                setup: SessionSetupOptions::default(),
            });
        }

        this
    }

    pub(crate) fn new_with_channels(
        launch_config: AcpLaunchConfig,
        agent_profiles: AgentProfileStore,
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
                            this.insert_slash_command(&top.name, window, cx);
                            return;
                        }
                    }
                    this.submit_prompt(window, cx);
                }
                _ => {}
            },
        )
        .detach();

        Self {
            command_input,
            profile_select,
            agent_profiles,
            registry_cache: None,
            selected_profile_id,
            session_setup: SessionSetupOptions::default(),
            slash_autocomplete_dismissed: false,
            text_input,
            thread,
            session_list: SessionListState::default(),
            debug_log,
            entry_view_state: EntryViewState::new(),
            diff_states: HashMap::new(),
            active_elicitation: None,
            message_queue: MessageQueue::default(),
            scroller,
            request_tx,
            config_selects: HashMap::new(),
            attached_files: vec![],
            connection_status: ConnectionStatus::Disconnected,
            cwd: launch_config.cwd,
            last_error: None,
            sidebar_open: true,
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
            }
            AgentEvent::Disconnected { reason } => {
                self.connection_status = ConnectionStatus::Disconnected;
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
                self.session_list.remove(session_id);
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
            | AgentEvent::CompactionUpdate { .. }
            | AgentEvent::CompactionSummaryChunk { .. }
            | AgentEvent::ReplayComplete
            | AgentEvent::AvailableCommandsUpdated(_)
            | AgentEvent::UsageUpdated { .. }
            | AgentEvent::PlanUpdated(_)
            | AgentEvent::PlanRemoved { .. }
            | AgentEvent::PermissionRequested(_)
            | AgentEvent::PermissionCancelled { .. }
            | AgentEvent::ElicitationRequested(_)
            | AgentEvent::ElicitationCancelled { .. }
            | AgentEvent::ElicitationCompleted { .. }
            | AgentEvent::Notice(_) => {}
        }

        // 2. Apply event to the headless AcpThread state machine
        let change = self.thread.update(cx, |thread, cx| {
            let change = thread.apply_event(&event);
            cx.notify();
            change
        });

        // 3. Sync EntryViewState, DiffState cache, Elicitation state & MessageScroller
        if matches!(change, ThreadChange::Reset) {
            self.entry_view_state.reset();
            self.diff_states.clear();
            self.active_elicitation = None;
            self.message_queue.clear();
        }
        self.sync_tool_diff_state(&change, cx);
        self.sync_active_elicitation(window, cx);
        let auto_changed = self
            .entry_view_state
            .sync_auto_expand_thought(self.thread.read(cx));
        let expected_len = self.thread.read(cx).entries().len();
        self.sync_scroller(change, &auto_changed, expected_len, cx);

        // 4. Auto-dispatch next queued follow-up prompt when the turn finishes
        if became_idle
            && self.connection_status.is_connected()
            && !self.thread.read(cx).is_replaying()
            && let Some(queued) = self.message_queue.on_turn_idle()
        {
            self.dispatch_prompt(queued.content, queued.files, cx);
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
            let thread = self.thread.read(cx);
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

    fn dispatch_prompt(&mut self, content: String, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.record_outgoing(
            "session/prompt",
            format!("{} chars, {} file(s)", content.len(), files.len()),
            cx,
        );
        let change = match self.request_tx.try_send(AgentRequest::Prompt {
            content: content.clone(),
            files: files.clone(),
        }) {
            Ok(_) => self.thread.update(cx, |thread, cx| {
                let c = thread.push_user_message(content, files);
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
                self.selected_profile_id = Some(profile.id);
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

    pub(crate) fn set_session_setup(
        &mut self,
        setup: SessionSetupOptions,
        start_new_session: bool,
        cx: &mut Context<Self>,
    ) {
        self.session_setup = setup;
        if start_new_session && self.connection_status.is_connected() {
            self.record_outgoing("session/new", "updated setup", cx);
            let _ = self.request_tx.try_send(AgentRequest::NewSession {
                setup: self.session_setup.clone(),
            });
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            if !active_slash_matches(self, cx).is_empty() {
                self.slash_autocomplete_dismissed = true;
                cx.notify();
            } else if self.connection_status.is_connected() && self.thread.read(cx).is_running() {
                self.cancel_turn(cx);
            }
        }
    }

    pub(crate) fn on_select_cwd(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                        chat.cwd = dir;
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

        let text = self.text_input.read(cx).text().to_string();
        if text.trim().is_empty() {
            return;
        }

        let files = std::mem::take(&mut self.attached_files);
        let is_running = self.thread.read(cx).is_running();

        if is_running {
            self.message_queue.enqueue(text, files);
        } else {
            self.dispatch_prompt(text, files, cx);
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
            self.dispatch_prompt(queued.content, queued.files, cx);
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
                self.dispatch_prompt(queued.content, queued.files, cx);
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
        cx: &mut Context<Self>,
    ) {
        self.entry_view_state.toggle_tool_call(tool_call_id);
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
        cx.notify();
    }

    pub fn change_mode(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let new_mode = if cx.theme().mode.is_dark() {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        change_color_mode(new_mode, window, cx);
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
        self.session_list.set_loading(true);
        self.record_outgoing(
            "session/list",
            if filter_cwd { "cwd" } else { "all" },
            cx,
        );
        let _ = self.request_tx.try_send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: None,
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
        self.session_list.set_loading(true);
        self.record_outgoing("session/list", "next page", cx);
        let _ = self.request_tx.try_send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: Some(cursor),
        });
        cx.notify();
    }

    pub(crate) fn toggle_session_cwd_filter(&mut self, cx: &mut Context<Self>) {
        let next = !self.session_list.filter_cwd();
        self.session_list.set_filter_cwd(next);
        self.refresh_sessions(cx);
    }

    pub(crate) fn resume_session(&mut self, session: SessionSummary, cx: &mut Context<Self>) {
        if !self.connection_status.is_connected() {
            return;
        }
        if self.connection_status.active_session_id() == Some(session.session_id.as_str()) {
            return;
        }
        self.record_outgoing("session/resume", session.session_id.clone(), cx);
        let _ = self.request_tx.try_send(AgentRequest::ResumeSession {
            session_id: session.session_id,
            cwd: session.cwd,
            title: session.title,
            setup: self.session_setup.clone(),
        });
        cx.notify();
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

impl Render for ChatAI {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items_len = self.thread.read(cx).entries().len();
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
            .on_click(cx.listener(Self::change_mode));

        let new_session_btn = Button::new("new-session")
            .icon(Icon::empty().path("icons/square-pen.svg"))
            .tooltip("New ACP session")
            .small()
            .ghost()
            .on_click(cx.listener(Self::new_session));

        let logout_btn = Button::new("logout-agent")
            .small()
            .ghost()
            .label("Sign out")
            .on_click(cx.listener(Self::on_logout_click));

        let disconnect_btn = Button::new("disconnect-agent")
            .small()
            .ghost()
            .label("Disconnect")
            .on_click(cx.listener(Self::on_connect_click));

        let cwd_btn = Button::new("select-cwd")
            .icon(Icon::new(IconName::Folder))
            .small()
            .ghost()
            .label(cwd_label)
            .tooltip(cwd_tooltip)
            .on_click(cx.listener(Self::on_select_cwd));

        let setup_btn = Button::new("open-session-setup")
            .icon(Icon::new(IconName::FolderOpen))
            .small()
            .ghost()
            .label("Context")
            .tooltip("Configure additional directories & system prompt")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_session_setup_sheet(window, cx);
            }));

        let agents_btn = Button::new("open-agents-manager")
            .icon(Icon::new(IconName::Settings2))
            .small()
            .ghost()
            .label("Agents")
            .tooltip("Manage saved ACP agent configurations")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_agents_manager_sheet(window, cx);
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
                        .child(cwd_btn)
                        .child(setup_btn)
                        .child(agents_btn)
                        .when(is_connected, |d| d.child(new_session_btn))
                        .when(can_logout, |d| d.child(logout_btn))
                        .when(is_connected || is_auth_required, |d| {
                            d.child(disconnect_btn)
                        })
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

        let main_pane = div()
            .p_2()
            .v_flex()
            .flex_grow(1.0)
            .min_w_0()
            .h_full()
            .when(!is_connected && !is_auth_required, |d| d.child(connect_bar))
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
            .child(composer);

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
                            },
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
                            },
                            SessionSummary {
                                session_id: "s-older".into(),
                                cwd: PathBuf::from("/workspace"),
                                title: Some("Older Session".into()),
                                updated_at: None,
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
            assert!(window.find("session-delete-1").visible());

            // Click boolean switch -> SetConfigOption(Boolean(true))
            window.click("cfg-bool-1", cx);
            // Click per-tool cancel -> CancelToolCall("tc-1")
            window.click("tool-cancel-1", cx);
            // Click delete button on second session -> DeleteSession("s-older")
            window.click("session-delete-1", cx);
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
                            },
                            SlashCommandUi {
                                name: "plan".into(),
                                description: "Draft plan".into(),
                                input_hint: None,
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
                            },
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
}
