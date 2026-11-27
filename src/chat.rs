use std::path::PathBuf;

use async_channel::{Sender, unbounded};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, ClipboardItem, Context, Div, Entity, FollowMode,
    InteractiveElement as _, IntoElement, ListAlignment, ListState, ParentElement as _,
    PathPromptOptions, Render, SharedString, Styled as _, Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IndexPath, Sizable as _, StyledExt as _,
        ThemeMode, TitleBar,
        alert::Alert,
        button::*,
        h_flex,
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        label::Label,
        select::{Select, SelectEvent, SelectState},
        separator::Separator,
        text::TextView,
    },
    div, list,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    handler::{handle_incoming, handle_outgoing},
    mermaid::MermaidPlugin,
    services::agent::{
        AcpLaunchConfig, AgentEvent, AgentRequest, AuthMethodKindUi, ConfigSelector,
        ConnectionStatus, FieldPatch, MessageRole, PendingPermission, PermissionDecision,
        UiMessage, spawn_terminal_auth,
    },
    theme::change_color_mode,
};

pub struct MessageState {
    messages: Vec<UiMessage>,
}

pub struct ChatAI {
    command_input: Entity<InputState>,
    text_input: Entity<TextareaState>,
    message_state: Entity<MessageState>,
    list_state: ListState,
    request_tx: Sender<AgentRequest>,
    config_select: Entity<SelectState<Vec<SharedString>>>,
    active_selector: Option<ConfigSelector>,
    attached_files: Vec<PathBuf>,
    pending_permissions: Vec<PendingPermission>,
    connection_status: ConnectionStatus,
    cwd: PathBuf,
    is_loading: bool,
    last_error: Option<String>,
}

impl ChatAI {
    pub fn view(window: &mut Window, cx: &mut App) -> Entity<ChatAI> {
        cx.new(|cx| ChatAI::new(window, cx))
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let launch_config = AcpLaunchConfig::from_env();

        let (event_tx, event_rx) = unbounded::<AgentEvent>();
        let (request_tx, request_rx) = unbounded::<AgentRequest>();

        // Spawn ACP v2 worker on background executor
        cx.background_executor()
            .spawn(handle_outgoing(request_rx, event_tx))
            .detach();

        // Spawn foreground event consumer with window access
        cx.spawn_in(window, async move |this, cx| {
            handle_incoming(this, event_rx, cx).await;
        })
        .detach();

        let list_state = ListState::new(0, ListAlignment::Bottom, px(200.));
        list_state.set_follow_mode(FollowMode::Tail);
        let message_state = cx.new(|_cx| MessageState { messages: vec![] });

        let config_select = cx.new(|cx| SelectState::new(Vec::<SharedString>::new(), None, window, cx));

        let initial_cmd = launch_config.agent_command.clone().unwrap_or_default();
        let command_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("ACP v2 agent command (e.g. agentpool serve-acp)");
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

        // Refresh virtual list whenever message count changes
        cx.observe(&message_state, |this: &mut ChatAI, _entity, cx| {
            let new_len = this.message_state.read(cx).messages.len();
            let old_len = this.list_state.item_count();
            if new_len > old_len {
                this.list_state.splice(old_len..old_len, new_len - old_len);
            } else if new_len != old_len {
                this.list_state.reset(new_len);
                this.list_state.set_follow_mode(FollowMode::Tail);
            }
            cx.notify();
        })
        .detach();

        // Subscribe to dynamic ACP session config option changes
        cx.subscribe_in(
            &config_select,
            window,
            |this, _entity, event: &SelectEvent<Vec<SharedString>>, _window, _cx| {
                if let SelectEvent::Confirm(Some(selected_name)) = event
                    && let Some(selector) = &this.active_selector
                    && let Some(option) = selector
                        .options
                        .iter()
                        .find(|opt| opt.name == selected_name.as_ref())
                {
                    let _ = this.request_tx.try_send(AgentRequest::SetConfigOption {
                        config_id: selector.id.clone(),
                        value_id: option.value.clone(),
                    });
                }
            },
        )
        .detach();

        let text_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 4)
                .soft_wrap(true)
                .placeholder("Ask the ACP agent anything...")
        });

        // Auto-connect if --agent / ACP_AGENT was provided
        if let Some(command) = launch_config.agent_command {
            let _ = request_tx.try_send(AgentRequest::Connect {
                command,
                cwd: launch_config.cwd.clone(),
            });
        }

        Self {
            command_input,
            text_input,
            message_state,
            list_state,
            request_tx,
            config_select,
            active_selector: None,
            attached_files: vec![],
            pending_permissions: vec![],
            connection_status: ConnectionStatus::Disconnected,
            cwd: launch_config.cwd,
            is_loading: false,
            last_error: None,
        }
    }

    pub fn handle_agent_event(
        &mut self,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AgentEvent::Connecting { command } => {
                self.connection_status = ConnectionStatus::Connecting(command);
                self.last_error = None;
                self.is_loading = false;
                self.pending_permissions.clear();
            }
            AgentEvent::AuthRequired {
                agent_name,
                agent_version,
                methods,
                message,
            } => {
                self.connection_status = ConnectionStatus::AuthRequired {
                    agent_name,
                    agent_version,
                    methods,
                    message,
                    in_progress: None,
                };
                self.last_error = None;
                self.is_loading = false;
            }
            AgentEvent::AuthInProgress { method_name } => {
                if let ConnectionStatus::AuthRequired { in_progress, .. } =
                    &mut self.connection_status
                {
                    *in_progress = Some(method_name);
                }
            }
            AgentEvent::Connected {
                agent_name,
                agent_version,
                session_id,
                config_options,
                auth_methods,
            } => {
                self.connection_status = ConnectionStatus::Connected {
                    agent_name,
                    agent_version,
                    session_id,
                    auth_methods,
                };
                self.last_error = None;
                self.is_loading = false;
                self.apply_config_options(config_options, window, cx);
            }
            AgentEvent::Disconnected { reason } => {
                self.connection_status = ConnectionStatus::Disconnected;
                self.is_loading = false;
                self.pending_permissions.clear();
                self.active_selector = None;
                if let Some(reason) = reason {
                    self.last_error = Some(reason);
                }
            }
            AgentEvent::SessionCreated {
                session_id,
                config_options,
            } => {
                if let ConnectionStatus::Connected {
                    session_id: current_sid,
                    ..
                } = &mut self.connection_status
                {
                    *current_sid = session_id;
                }
                self.is_loading = false;
                self.pending_permissions.clear();
                self.message_state.update(cx, |state, cx| {
                    state.messages.clear();
                    cx.notify();
                });
                self.apply_config_options(config_options, window, cx);
            }
            AgentEvent::AgentMessageChunk { message_id, text } => {
                self.append_stream_chunk(MessageRole::Assistant, message_id, text, cx);
            }
            AgentEvent::AgentMessagePatch {
                message_id,
                content,
            } => {
                self.patch_stream_message(MessageRole::Assistant, message_id, content, cx);
            }
            AgentEvent::AgentThoughtChunk { message_id, text } => {
                self.append_stream_chunk(MessageRole::Thought, message_id, text, cx);
            }
            AgentEvent::AgentThoughtPatch {
                message_id,
                content,
            } => {
                self.patch_stream_message(MessageRole::Thought, message_id, content, cx);
            }
            AgentEvent::ToolCallUpdate {
                id,
                title,
                status,
                content,
            } => {
                self.message_state.update(cx, |state, cx| {
                    if let Some(existing) = state.messages.iter_mut().rev().find(|m| {
                        m.tool_call
                            .as_ref()
                            .is_some_and(|tc| tc.id == id)
                    }) {
                        if let Some(tc) = &mut existing.tool_call {
                            match title {
                                FieldPatch::Set(t) => tc.title = t,
                                FieldPatch::Clear => tc.title = id.clone(),
                                FieldPatch::Unchanged => {}
                            }
                            match status {
                                FieldPatch::Set(s) => tc.status = s,
                                FieldPatch::Clear => tc.status = "pending".to_string(),
                                FieldPatch::Unchanged => {}
                            }
                        }
                        match content {
                            FieldPatch::Set(c) => existing.content = c,
                            FieldPatch::Clear => existing.content.clear(),
                            FieldPatch::Unchanged => {}
                        }
                    } else {
                        let initial_title = match title {
                            FieldPatch::Set(t) if !t.is_empty() => t,
                            _ => id.clone(),
                        };
                        let initial_status = match status {
                            FieldPatch::Set(s) => s,
                            _ => "pending".to_string(),
                        };
                        let initial_content = match content {
                            FieldPatch::Set(c) => Some(c),
                            _ => None,
                        };
                        state.messages.push(UiMessage::tool_call(
                            id,
                            initial_title,
                            initial_status,
                            initial_content,
                        ));
                    }
                    cx.notify();
                });
            }
            AgentEvent::ToolCallContentChunk { id, content } => {
                self.message_state.update(cx, |state, cx| {
                    if let Some(existing) = state.messages.iter_mut().rev().find(|m| {
                        m.tool_call
                            .as_ref()
                            .is_some_and(|tc| tc.id == id)
                    }) {
                        if !existing.content.is_empty() {
                            existing.content.push('\n');
                        }
                        existing.content.push_str(&content);
                    } else {
                        state.messages.push(UiMessage::tool_call(
                            id.clone(),
                            id,
                            "running".to_string(),
                            Some(content),
                        ));
                    }
                    cx.notify();
                });
            }
            AgentEvent::SessionState {
                is_busy,
                stop_reason,
            } => {
                self.is_loading = is_busy;
                if !is_busy {
                    if let Some(reason) = stop_reason {
                        tracing::debug!("ACP v2 session idle (stop_reason={reason})");
                    }
                }
            }
            AgentEvent::ConfigOptionsUpdated(options) => {
                self.apply_config_options(options, window, cx);
            }
            AgentEvent::PermissionRequested(perm) => {
                self.pending_permissions.push(perm);
            }
            AgentEvent::Notice(msg) => {
                self.add_message(UiMessage::notice(msg), cx);
            }
            AgentEvent::Error(err) => {
                self.is_loading = false;
                if self.connection_status.is_connected() {
                    self.add_message(UiMessage::error(err), cx);
                } else {
                    self.last_error = Some(err);
                }
            }
        }
        cx.notify();
    }

    fn apply_config_options(
        &mut self,
        options: Vec<ConfigSelector>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Prefer the model selector if advertised; otherwise use the first select option.
        let chosen = options
            .iter()
            .find(|opt| opt.is_model)
            .or_else(|| options.first())
            .cloned();

        if let Some(selector) = chosen {
            let labels: Vec<SharedString> = selector
                .options
                .iter()
                .map(|o| SharedString::from(o.name.clone()))
                .collect();
            let selected_ix = selector
                .options
                .iter()
                .position(|o| o.value == selector.current_value)
                .map(IndexPath::new);

            self.config_select.update(cx, |state, cx| {
                state.set_items(labels, window, cx);
                state.set_selected_index(selected_ix, window, cx);
            });
            self.active_selector = Some(selector);
        } else {
            self.active_selector = None;
        }
    }

    fn append_stream_chunk(
        &mut self,
        role: MessageRole,
        message_id: String,
        chunk: String,
        cx: &mut Context<Self>,
    ) {
        self.message_state.update(cx, |state, cx| {
            if let Some(existing) = state.messages.iter_mut().rev().find(|m| {
                m.role == role && m.message_id.as_deref() == Some(message_id.as_str())
            }) {
                existing.content.push_str(&chunk);
            } else {
                let msg = match role {
                    MessageRole::Thought => UiMessage::thought(Some(message_id), chunk),
                    _ => UiMessage::assistant(Some(message_id), chunk),
                };
                state.messages.push(msg);
            }
            cx.notify();
        });
    }

    fn patch_stream_message(
        &mut self,
        role: MessageRole,
        message_id: String,
        patch: FieldPatch<String>,
        cx: &mut Context<Self>,
    ) {
        let FieldPatch::Set(new_content) = patch else {
            if matches!(patch, FieldPatch::Clear) {
                self.message_state.update(cx, |state, cx| {
                    if let Some(existing) = state.messages.iter_mut().rev().find(|m| {
                        m.role == role && m.message_id.as_deref() == Some(message_id.as_str())
                    }) {
                        existing.content.clear();
                        cx.notify();
                    }
                });
            }
            return;
        };

        self.message_state.update(cx, |state, cx| {
            if let Some(existing) = state.messages.iter_mut().rev().find(|m| {
                m.role == role && m.message_id.as_deref() == Some(message_id.as_str())
            }) {
                existing.content = new_content;
            } else {
                let msg = match role {
                    MessageRole::Thought => UiMessage::thought(Some(message_id), new_content),
                    _ => UiMessage::assistant(Some(message_id), new_content),
                };
                state.messages.push(msg);
            }
            cx.notify();
        });
    }

    pub fn add_message(&mut self, message: UiMessage, cx: &mut Context<Self>) {
        self.message_state.update(cx, |state, cx| {
            state.messages.push(message);
            cx.notify();
        });
    }

    fn connect_agent(&mut self, cx: &mut Context<Self>) {
        let command = self.command_input.read(cx).value().trim().to_string();
        if command.is_empty() {
            self.last_error = Some("Enter an ACP v2 agent command to connect.".to_string());
            cx.notify();
            return;
        }
        self.last_error = None;
        let _ = self.request_tx.try_send(AgentRequest::Connect {
            command,
            cwd: self.cwd.clone(),
        });
        cx.notify();
    }

    fn on_connect_click(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.connection_status.is_connected()
            || self.connection_status.is_connecting()
            || self.connection_status.is_auth_required()
        {
            let _ = self.request_tx.try_send(AgentRequest::Disconnect);
        } else {
            self.connect_agent(cx);
        }
    }

    fn on_logout_click(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.connection_status.can_logout() {
            let _ = self.request_tx.try_send(AgentRequest::Logout);
            cx.notify();
        }
    }

    fn on_retry_session(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.request_tx.try_send(AgentRequest::RetrySession);
        cx.notify();
    }

    fn on_submit_or_cancel(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_loading {
            let _ = self.request_tx.try_send(AgentRequest::Cancel);
            return;
        }

        if !self.connection_status.is_connected() {
            return;
        }

        let text = self.text_input.read(cx).text().to_string();
        if text.trim().is_empty() {
            return;
        }

        let files = std::mem::take(&mut self.attached_files);

        match self.request_tx.try_send(AgentRequest::Prompt {
            content: text.clone(),
            files,
        }) {
            Ok(_) => {
                self.add_message(UiMessage::user(text), cx);
                self.is_loading = true;
            }
            Err(e) => {
                self.add_message(UiMessage::error(format!("Failed to send prompt: {e}")), cx);
            }
        }

        self.text_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    fn respond_permission(
        &mut self,
        request_id: u64,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        self.pending_permissions
            .retain(|p| p.request_id != request_id);
        let _ = self.request_tx.try_send(AgentRequest::RespondPermission {
            request_id,
            decision,
        });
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
        let _ = self.request_tx.try_send(AgentRequest::NewSession);
        cx.notify();
    }

    fn attachment_label(&self) -> String {
        match self.attached_files.len() {
            0 => "Attach file".to_string(),
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        }
    }

    fn on_attach_file(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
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

    fn render_assistant(&self, ix: usize, item: UiMessage) -> Div {
        let id: SharedString = format!("chat-{ix}").into();
        div().p_2().child(
            TextView::markdown(id, item.content)
                .selectable(true)
                .plugin(MermaidPlugin),
        )
    }

    fn render_thought(&self, ix: usize, item: UiMessage, cx: &Context<Self>) -> Div {
        let id: SharedString = format!("thought-{ix}").into();
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(cx.theme().muted)
            .text_color(cx.theme().muted_foreground)
            .child(Label::new("Thinking").id(("thought-label", ix)).text_xs())
            .child(TextView::markdown(id, item.content).selectable(true))
    }

    fn render_tool_call(&self, ix: usize, item: UiMessage, cx: &Context<Self>) -> Div {
        let (title, status) = item
            .tool_call
            .map(|tc| (tc.title, tc.status))
            .unwrap_or_else(|| ("Tool".to_string(), "pending".to_string()));
        let id: SharedString = format!("tool-{ix}").into();

        div()
            .p_2()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .rounded_md()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(Label::new(title).id(("tool-title", ix)).text_sm())
                    .child(
                        Label::new(status)
                            .id(("tool-status", ix))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    ),
            )
            .when(!item.content.trim().is_empty(), |d| {
                d.child(TextView::markdown(id, item.content).selectable(true))
            })
    }

    fn render_user(&self, ix: usize, item: UiMessage, cx: &Context<Self>) -> Div {
        let id: SharedString = format!("user-{ix}").into();
        div()
            .p_2()
            .border_1()
            .bg(cx.theme().list_even)
            .border_color(cx.theme().border)
            .rounded_lg()
            .child(
                TextView::markdown(id, item.content)
                    .selectable(true)
                    .plugin(MermaidPlugin),
            )
    }

    fn render_system(&self, ix: usize, item: UiMessage) -> Div {
        let id: SharedString = format!("system-{ix}").into();
        div().child(Alert::error(id, item.content))
    }

    fn render_entry(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let Some(item) = self.message_state.read(cx).messages.get(ix).cloned() else {
            return div().into_any_element();
        };

        let elem = match item.role {
            MessageRole::Assistant => self.render_assistant(ix, item),
            MessageRole::Thought => self.render_thought(ix, item, cx),
            MessageRole::ToolCall => self.render_tool_call(ix, item, cx),
            MessageRole::User => self.render_user(ix, item, cx),
            MessageRole::System => self.render_system(ix, item),
        };

        div()
            .id(("chat-entry", ix))
            .p_1()
            .child(elem)
            .into_any_element()
    }

    fn render_permission_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let perm = self.pending_permissions.first()?.clone();
        let req_id = perm.request_id;

        let mut buttons = h_flex().gap_2().flex_wrap();
        for opt in perm.options {
            let opt_id = opt.option_id.clone();
            let btn_id: SharedString = format!("perm-{req_id}-{opt_id}").into();
            let btn = Button::new(btn_id)
                .small()
                .label(opt.name)
                .map(|b| if opt.is_allow { b.primary() } else { b.ghost() })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.respond_permission(
                        req_id,
                        PermissionDecision::Selected(opt_id.clone()),
                        cx,
                    );
                }));
            buttons = buttons.child(btn);
        }

        buttons = buttons.child(
            Button::new(SharedString::from(format!("perm-{req_id}-cancel")))
                .small()
                .ghost()
                .label("Cancel")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.respond_permission(req_id, PermissionDecision::Cancelled, cx);
                })),
        );

        Some(
            div()
                .mb_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().warning)
                .bg(cx.theme().popover)
                .flex()
                .flex_col()
                .gap_2()
                .child(Label::new(format!("Permission required: {}", perm.title)))
                .when_some(perm.description, |d, desc| {
                    d.child(
                        Label::new(desc)
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                })
                .child(buttons),
        )
    }

    fn render_auth_card(&self, cx: &mut Context<Self>) -> Option<Div> {
        let ConnectionStatus::AuthRequired {
            agent_name,
            methods,
            message,
            in_progress,
            ..
        } = &self.connection_status
        else {
            return None;
        };

        let is_busy = in_progress.is_some();
        let mut method_list = div().flex().flex_col().gap_2();

        for (ix, method) in methods.iter().enumerate() {
            let method_id = method.method_id.clone();
            let method_name = method.name.clone();
            let desc = method.description.clone();

            let row = match &method.kind {
                AuthMethodKindUi::Agent => {
                    let is_this_loading = in_progress.as_deref() == Some(method.name.as_str());
                    let btn_id: SharedString = format!("auth-agent-{ix}").into();
                    let req_method_id = method_id.clone();
                    let req_method_name = method_name.clone();

                    div()
                        .id(("auth-method", ix))
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .gap_2()
                                .child(
                                    Label::new(method_name)
                                        .id(("auth-name", ix))
                                        .text_sm(),
                                )
                                .child(
                                    Button::new(btn_id)
                                        .primary()
                                        .small()
                                        .loading(is_this_loading)
                                        .disabled(is_busy)
                                        .label(if is_this_loading {
                                            "Signing in..."
                                        } else {
                                            "Sign in"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let _ = this.request_tx.try_send(
                                                AgentRequest::Authenticate {
                                                    method_id: req_method_id.clone(),
                                                    method_name: req_method_name.clone(),
                                                },
                                            );
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when_some(desc, |d, text| {
                            d.child(
                                Label::new(text)
                                    .id(("auth-desc", ix))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground),
                            )
                        })
                }
                AuthMethodKindUi::Terminal {
                    base_command,
                    args,
                    env,
                    display_command,
                } => {
                    let base = base_command.clone();
                    let args = args.clone();
                    let env = env.clone();
                    let cmd_for_copy = display_command.clone();
                    let cmd_display = display_command.clone();

                    div()
                        .id(("auth-method", ix))
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Label::new(method_name)
                                .id(("auth-name", ix))
                                .text_sm(),
                        )
                        .when_some(desc, |d, text| {
                            d.child(
                                Label::new(text)
                                    .id(("auth-desc", ix))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground),
                            )
                        })
                        .child(
                            div()
                                .p_2()
                                .rounded_sm()
                                .bg(cx.theme().muted)
                                .child(
                                    Label::new(cmd_display)
                                        .id(("auth-cmd", ix))
                                        .text_xs(),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new(SharedString::from(format!("auth-term-run-{ix}")))
                                        .primary()
                                        .small()
                                        .label("Run in Terminal")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(err) = spawn_terminal_auth(
                                                &base,
                                                &args,
                                                &env,
                                                &this.cwd,
                                            ) {
                                                this.last_error = Some(format!("{err}"));
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("auth-term-copy-{ix}")))
                                        .ghost()
                                        .small()
                                        .label("Copy command")
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                cmd_for_copy.clone(),
                                            ));
                                        })),
                                ),
                        )
                }
            };

            method_list = method_list.child(row);
        }

        Some(
            div()
                .mb_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().accent)
                .bg(cx.theme().popover)
                .flex()
                .flex_col()
                .gap_2()
                .child(Label::new(format!("Sign in to {agent_name}")))
                .when_some(message.clone(), |d, msg| {
                    d.child(
                        Label::new(msg)
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                })
                .when(methods.is_empty(), |d| {
                    d.child(
                        Label::new("Authenticate the agent in your environment, then click Retry.")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                })
                .child(method_list)
                .child(
                    h_flex().justify_end().child(
                        Button::new("auth-retry-session")
                            .ghost()
                            .small()
                            .disabled(is_busy)
                            .label("I've signed in — Retry")
                            .on_click(cx.listener(Self::on_retry_session)),
                    ),
                ),
        )
    }
}

impl Render for ChatAI {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items_len = self.message_state.read(cx).messages.len();
        let is_connected = self.connection_status.is_connected();
        let is_connecting = self.connection_status.is_connecting();
        let is_auth_required = self.connection_status.is_auth_required();
        let can_logout = self.connection_status.can_logout();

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
            } => match agent_version {
                Some(ver) => format!("{agent_name} v{ver}"),
                None => agent_name.clone(),
            },
        };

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

        let header = TitleBar::new().child(
            h_flex()
                .w_full()
                .py_1()
                .pr_1()
                .justify_between()
                .child(Label::new(title_text))
                .child(
                    div()
                        .pr(px(5.0))
                        .flex()
                        .items_center()
                        .gap_1()
                        .when(is_connected, |d| d.child(new_session_btn))
                        .when(can_logout, |d| d.child(logout_btn))
                        .when(is_connected || is_auth_required, |d| {
                            d.child(disconnect_btn)
                        })
                        .child(theme_toggle),
                ),
        );

        let connect_bar = div()
            .p_2()
            .flex()
            .items_center()
            .gap_2()
            .child(div().flex_grow(1.0).child(Input::new(&self.command_input)))
            .child(
                Button::new("connect-agent")
                    .primary()
                    .small()
                    .loading(is_connecting)
                    .label(if is_connecting {
                        "Connecting"
                    } else {
                        "Connect"
                    })
                    .on_click(cx.listener(Self::on_connect_click)),
            );

        let empty_content = div()
            .flex()
            .flex_col()
            .flex_grow(1.0)
            .justify_end()
            .gap_3()
            .p_4()
            .when_some(self.last_error.clone(), |d, err| {
                d.child(Alert::error("acp-error", err))
            })
            .when(!is_connected && !is_connecting && !is_auth_required, |d| {
                d.child(
                    Label::new(
                        "Enter an ACP v2 agent command above (or pass --agent / ACP_AGENT) to start.",
                    )
                    .text_sm()
                    .text_color(cx.theme().muted_foreground),
                )
            })
            .when(is_connected, |d| {
                d.child(
                    div()
                        .flex()
                        .w_full()
                        .gap_2()
                        .justify_start()
                        .items_center()
                        .child(Icon::empty().path("icons/pencil-line.svg"))
                        .child(Label::new("Connected over ACP v2 — ask anything")),
                )
            });

        let form_header = div()
            .flex()
            .gap_1()
            .p_2()
            .justify_start()
            .items_center()
            .child(
                Button::new("add-file")
                    .icon(Icon::empty().path("icons/paperclip.svg"))
                    .ghost()
                    .mr_1()
                    .disabled(!is_connected)
                    .on_click(cx.listener(Self::on_attach_file)),
            )
            .child(Separator::vertical())
            .child(Label::new(self.attachment_label()).pl_2());

        let selector_slot = if let Some(selector) = &self.active_selector {
            div()
                .flex()
                .justify_start()
                .gap_1()
                .pl_2()
                .items_center()
                .child(
                    Label::new(selector.name.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(Select::new(&self.config_select).appearance(false))
        } else {
            div()
                .flex()
                .justify_start()
                .gap_1()
                .pl_2()
                .items_center()
                .child(
                    Label::new(if is_connected { "ACP v2" } else { "Offline" })
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
        };

        let submit_button = if self.is_loading {
            Button::new("cancel-turn")
                .rounded_full()
                .small()
                .danger()
                .icon(Icon::empty().path("icons/x.svg"))
                .tooltip("Cancel active work")
                .on_click(cx.listener(Self::on_submit_or_cancel))
        } else {
            Button::new("send")
                .rounded_full()
                .bg(cx.theme().accent)
                .disabled(!is_connected)
                .icon(Icon::empty().path("icons/move-up.svg"))
                .tooltip("Send prompt")
                .on_click(cx.listener(Self::on_submit_or_cancel))
        };

        let form_footer = div()
            .flex()
            .gap_2()
            .p_2()
            .justify_between()
            .items_center()
            .child(selector_slot)
            .child(submit_button);

        let form = div()
            .flex()
            .flex_col()
            .justify_between()
            .rounded_2xl()
            .border_1()
            .border_color(cx.theme().border.opacity(0.8))
            .bg(cx.theme().popover)
            .h(px(180.))
            .shadow_lg()
            .w_full()
            .child(
                div().flex().flex_col().child(form_header).child(
                    Textarea::new(&self.text_input)
                        .appearance(false)
                        .disabled(!is_connected),
                ),
            )
            .child(form_footer);

        let auth_card = self.render_auth_card(cx);
        let permission_bar = self.render_permission_bar(cx);

        div()
            .v_flex()
            .size_full()
            .child(header)
            .when(!is_connected && !is_auth_required, |d| d.child(connect_bar))
            .child(
                div()
                    .p_2()
                    .v_flex()
                    .flex_grow(1.0)
                    .size_full()
                    .when(items_len == 0, |d| d.child(empty_content))
                    .when(items_len > 0, |d| {
                        d.child(
                            div().p_2().flex_grow(1.0).size_full().flex().child(
                                list(
                                    self.list_state.clone(),
                                    cx.processor(|this, ix, _window, cx| {
                                        this.render_entry(ix, cx)
                                    }),
                                )
                                .size_full(),
                            ),
                        )
                    })
                    .when_some(auth_card, |d, card| d.child(card))
                    .when_some(permission_bar, |d, bar| d.child(bar))
                    .child(form),
            )
    }
}
