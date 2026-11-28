//! Session, composer, subagent, queue, permission, and elicitation actions on [`ChatAI`].

use std::path::PathBuf;

use gpui_kit::{
    ClickEvent, Context, PathPromptOptions, Window,
    component::{ActiveTheme as _, ThemeMode},
};

use super::{ChatAI, ConnectionId};
use crate::{
    services::agent::{
        AgentRequest, ConfigOptionValueUi, ElicitationDecision, PermissionDecision,
        SessionSummary, SlashCommandUi,
    },
    settings::ThemePreference,
    theme::change_color_mode,
    thread::{QueueEntryId, ThreadChange},
    ui::{file_viewer::open_file_viewer_sheet, overlays::open_debug_log_sheet},
};

impl ChatAI {
    pub(crate) fn record_outgoing(
        &mut self,
        kind: &str,
        summary: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.active_connection().record_outgoing(kind, summary, cx);
    }

    pub(crate) fn respond_elicitation(
        &mut self,
        request_id: u64,
        decision: ElicitationDecision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Resolve across both open sessions AND fallback_session (e.g. request-scoped auth elicitations).
        let conn = self.active_connection_mut();
        for session in conn
            .open_sessions
            .values_mut()
            .chain(std::iter::once(&mut conn.fallback_session))
        {
            session.thread.update(cx, |thread, cx| {
                if thread.resolve_elicitation(request_id).is_some() {
                    cx.notify();
                }
            });
            if session
                .active_elicitation
                .as_ref()
                .is_some_and(|(id, _, _)| *id == request_id)
            {
                session.active_elicitation = None;
            }
            session.sync_active_elicitation(window, cx);
        }
        let label = match &decision {
            ElicitationDecision::Accept(vals) => {
                format!("#{request_id} accept ({} fields)", vals.len())
            }
            ElicitationDecision::Decline => format!("#{request_id} decline"),
            ElicitationDecision::Cancel => format!("#{request_id} cancel"),
        };
        self.record_outgoing("elicitation/respond", label, cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::RespondElicitation {
                request_id,
                decision,
            });
        cx.notify();
    }

    fn dispatch_prompt(
        &mut self,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let conn_id = self.active_connection_id;
        let target_sid = self.active_connection().active_session_id.clone();
        self.dispatch_prompt_for_session_on(conn_id, target_sid, content, files, skills, cx);
    }

    pub(super) fn dispatch_prompt_for_session_on(
        &mut self,
        connection_id: ConnectionId,
        session_id: Option<String>,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let summary = if skills.is_empty() {
            format!("{} chars, {} file(s)", content.len(), files.len())
        } else {
            format!(
                "{} chars, {} file(s), {} skill(s): {}",
                content.len(),
                files.len(),
                skills.len(),
                skills.join(", ")
            )
        };
        let Some(conn) = self.connection_by_id_mut(connection_id) else {
            return;
        };
        conn.record_outgoing("session/prompt", summary, cx);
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
        let send_res = conn.send(AgentRequest::Prompt {
            session_id: session_id.clone(),
            content,
            files: files.clone(),
            skills,
        });

        let session = match session_id.as_deref() {
            Some(sid) if conn.open_sessions.contains_key(sid) => {
                conn.open_sessions.get_mut(sid).expect("open session")
            }
            _ => conn.active_session_mut(),
        };

        let change = match send_res {
            Ok(_) => session.thread.update(cx, |thread, cx| {
                let c = thread.push_user_message(display_content, files);
                cx.notify();
                c
            }),
            Err(e) => session.thread.update(cx, |thread, cx| {
                let c = thread.push_error(format!("Failed to send prompt: {e}"));
                cx.notify();
                c
            }),
        };
        let is_viewing_root = session.viewed_subagent_id.is_none();
        if is_viewing_root {
            let view_scope = session.viewed_scope_key().to_string();
            let auto_changed = session
                .entry_view_state
                .sync_auto_expand_thought(&view_scope, session.thread.read(cx));
            let expected_len = session.thread.read(cx).entries().len();
            session.sync_scroller(change, &auto_changed, expected_len, cx);
        }
    }

    pub(crate) fn set_boolean_config_option(
        &mut self,
        config_id: String,
        value: bool,
        cx: &mut Context<Self>,
    ) {
        let session_id = self.active_connection().active_session_id.clone();
        self.record_outgoing(
            "session/set_config_option",
            format!("{config_id}={value}"),
            cx,
        );
        let _ = self
            .active_connection()
            .send(AgentRequest::SetConfigOption {
                session_id,
                config_id,
                value: ConfigOptionValueUi::Boolean(value),
            });
        cx.notify();
    }

    pub(crate) fn cancel_tool_call(&mut self, tool_call_id: String, cx: &mut Context<Self>) {
        // Route to the inspected subagent session if viewing one, otherwise the active root session.
        let session_id = self
            .active_session()
            .viewed_subagent_id
            .clone()
            .or_else(|| self.active_connection().active_session_id.clone());
        self.record_outgoing("tool_call/cancel", tool_call_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::CancelToolCall {
                session_id,
                tool_call_id,
            });
        cx.notify();
    }

    pub(crate) fn cancel_terminal(&mut self, terminal_id: String, cx: &mut Context<Self>) {
        // Route to the inspected subagent session if viewing one, otherwise the active root session.
        let session_id = self
            .active_session()
            .viewed_subagent_id
            .clone()
            .or_else(|| self.active_connection().active_session_id.clone());
        self.record_outgoing("terminal/cancel", terminal_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::CancelTerminal {
                session_id,
                terminal_id,
            });
        cx.notify();
    }

    pub(crate) fn inspect_subagent(
        &mut self,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let session = self.active_session_mut();
        let next =
            session_id.filter(|sid| session.thread.read(cx).session_id() != Some(sid.as_str()));
        if session.viewed_subagent_id == next {
            return;
        }
        session.viewed_subagent_id = next;
        let len = session
            .viewed_thread(session.thread.read(cx))
            .entries()
            .len();
        if len > 0 {
            session.sync_tool_diff_state(&ThreadChange::Appended(0..len), cx);
        }
        session.scroller.update(cx, |scroller, cx| {
            scroller.reset(len, cx);
        });
        cx.notify();
    }

    pub(crate) fn inspect_subagent_in_session(
        &mut self,
        root_session_id: &str,
        subagent_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.active_connection().active_session_id.as_deref() != Some(root_session_id) {
            self.focus_open_session(root_session_id, cx);
        }
        self.inspect_subagent(Some(subagent_id), cx);
    }

    pub(crate) fn toggle_sidebar_tree_node(&mut self, session_id: String, cx: &mut Context<Self>) {
        let collapsed = &mut self.active_connection_mut().collapsed_subagent_nodes;
        if !collapsed.remove(&session_id) {
            collapsed.insert(session_id);
        }
        cx.notify();
    }

    pub(crate) fn cancel_subagent(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        self.record_outgoing("session/cancel", format!("subagent {session_id}"), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::CancelSubagent { session_id });
        cx.notify();
    }

    pub(crate) fn toggle_compaction(
        &mut self,
        entry_ix: usize,
        compaction_id: &str,
        cx: &mut Context<Self>,
    ) {
        let session = self.active_session_mut();
        let scope = session.viewed_scope_key().to_string();
        session
            .entry_view_state
            .toggle_compaction(&scope, compaction_id);
        session.scroller.update(cx, |scroller, cx| {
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

    pub(crate) fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        let session_id = self.active_connection().active_session_id.clone();
        if !self.active_session().message_queue.is_empty() {
            self.active_session_mut().message_queue.pause();
        }
        self.record_outgoing("session/cancel", "", cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::Cancel { session_id });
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
        if !self.active_connection().is_connected() {
            return;
        }

        let mut text = self.active_session().text_input.read(cx).text().to_string();
        let mut skills = std::mem::take(&mut self.active_session_mut().selected_skills);

        // If the user typed `/skill-name ...` where `skill-name` matches an agent-advertised
        // ACP Agent Skill, promote it to a structured `SkillReference` content block.
        if let Some(after_slash) = text.trim_start().strip_prefix('/') {
            let token_end = after_slash
                .find(char::is_whitespace)
                .unwrap_or(after_slash.len());
            let token = &after_slash[..token_end];
            let matched_skill = self
                .active_thread_entity()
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

        let files = std::mem::take(&mut self.active_session_mut().attached_files);
        let is_running = self.active_thread_entity().read(cx).is_running();

        if is_running {
            self.active_session_mut()
                .message_queue
                .enqueue(text, files, skills);
        } else {
            self.dispatch_prompt(text, files, skills, cx);
        }

        let session = self.active_session_mut();
        session.slash_autocomplete_dismissed = false;
        session.text_input.update(cx, |input, cx| {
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
            let current = self.active_session().text_input.read(cx).text().to_string();
            let trimmed = current.trim_start();
            if trimmed.starts_with('/') && !trimmed.chars().any(char::is_whitespace) {
                self.active_session().text_input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                });
            }
            self.active_session_mut().slash_autocomplete_dismissed = false;
            cx.notify();
        } else {
            self.insert_slash_command(&cmd.name, window, cx);
        }
    }

    pub(crate) fn attach_skill(&mut self, name: String, cx: &mut Context<Self>) {
        let skills = &mut self.active_session_mut().selected_skills;
        if !name.trim().is_empty() && !skills.iter().any(|s| s == &name) {
            skills.push(name);
            cx.notify();
        }
    }

    pub(crate) fn remove_selected_skill(&mut self, index: usize, cx: &mut Context<Self>) {
        let skills = &mut self.active_session_mut().selected_skills;
        if index < skills.len() {
            skills.remove(index);
            cx.notify();
        }
    }

    pub(crate) fn insert_slash_command(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.active_session().text_input.read(cx).text().to_string();
        let trimmed = current.trim_start();
        let next = if trimmed.is_empty() || (trimmed.starts_with('/') && !trimmed.contains(' ')) {
            format!("/{name} ")
        } else {
            format!("/{name} {trimmed}")
        };
        let session = self.active_session_mut();
        session.slash_autocomplete_dismissed = true;
        session.text_input.update(cx, |input, cx| {
            input.set_value(&next, window, cx);
        });
        cx.notify();
    }

    pub(crate) fn send_queued_now(&mut self, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        let session_id = self.active_connection().active_session_id.clone();
        let is_running = self.active_thread_entity().read(cx).is_running();
        if let Some(queued) = self
            .active_session_mut()
            .message_queue
            .request_send_front_now(is_running)
        {
            self.dispatch_prompt(queued.content, queued.files, queued.skills, cx);
        } else if is_running {
            let _ = self
                .active_connection()
                .send(AgentRequest::Cancel { session_id });
        }
        cx.notify();
    }

    pub(crate) fn toggle_queue_paused(&mut self, cx: &mut Context<Self>) {
        let paused = self.active_session().message_queue.is_paused();
        if paused {
            self.active_session_mut().message_queue.resume();
            if self.active_connection().is_connected()
                && !self.active_thread_entity().read(cx).is_running()
                && let Some(queued) = self.active_session_mut().message_queue.on_turn_idle()
            {
                self.dispatch_prompt(queued.content, queued.files, queued.skills, cx);
            }
        } else {
            self.active_session_mut().message_queue.pause();
        }
        cx.notify();
    }

    pub(crate) fn remove_queued_message(&mut self, id: QueueEntryId, cx: &mut Context<Self>) {
        self.active_session_mut().message_queue.remove(id);
        cx.notify();
    }

    pub(crate) fn respond_permission(
        &mut self,
        request_id: u64,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        for session in self
            .active_connection()
            .open_sessions
            .values()
            .chain(std::iter::once(&self.active_connection().fallback_session))
        {
            session.thread.update(cx, |thread, cx| {
                if thread.resolve_permission(request_id).is_some() {
                    cx.notify();
                }
            });
        }
        let _ = self
            .active_connection()
            .send(AgentRequest::RespondPermission {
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
        let session = self.active_session_mut();
        let scope = session.viewed_scope_key().to_string();
        session
            .entry_view_state
            .toggle_tool_call(&scope, tool_call_id, default_open);
        session.scroller.update(cx, |scroller, cx| {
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
        let session = self.active_session_mut();
        let scope = session.viewed_scope_key().to_string();
        session
            .entry_view_state
            .toggle_thinking_block(&scope, entry_ix, chunk_ix);
        session.scroller.update(cx, |scroller, cx| {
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
        self.persist_settings(cx);
        cx.notify();
    }

    pub(super) fn set_theme_mode(
        &mut self,
        new_mode: ThemeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_store.settings_mut().theme = if new_mode.is_dark() {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        self.persist_settings(cx);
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
        if !self.active_connection().is_connected() {
            return;
        }
        self.record_outgoing("session/new", "", cx);
        let setup = self.session_setup.clone();
        let _ = self
            .active_connection()
            .send(AgentRequest::NewSession { setup });
        cx.notify();
    }

    pub(crate) fn close_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        self.record_outgoing("session/close", session_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::CloseSession { session_id });
        cx.notify();
    }

    pub(crate) fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        let (filter_cwd, show_archived) = {
            let conn = self.active_connection_mut();
            let filter_cwd = conn.session_list.filter_cwd();
            let show_archived = conn.session_list.show_archived();
            conn.session_list.set_loading(true);
            (filter_cwd, show_archived)
        };
        self.record_outgoing(
            "session/list",
            if filter_cwd { "cwd" } else { "all" },
            cx,
        );
        let _ = self.active_connection().send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: None,
            show_archived,
        });
        cx.notify();
    }

    pub(crate) fn load_more_sessions(&mut self, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        let Some(cursor) = self
            .active_connection()
            .session_list
            .next_cursor()
            .map(str::to_string)
        else {
            return;
        };
        let (filter_cwd, show_archived) = {
            let conn = self.active_connection_mut();
            let filter_cwd = conn.session_list.filter_cwd();
            let show_archived = conn.session_list.show_archived();
            conn.session_list.set_loading(true);
            (filter_cwd, show_archived)
        };
        self.record_outgoing("session/list", "next page", cx);
        let _ = self.active_connection().send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: Some(cursor),
            show_archived,
        });
        cx.notify();
    }

    pub(crate) fn toggle_session_cwd_filter(&mut self, cx: &mut Context<Self>) {
        let next = !self.active_connection().session_list.filter_cwd();
        self.active_connection_mut()
            .session_list
            .set_filter_cwd(next);
        self.refresh_sessions(cx);
    }

    pub(crate) fn toggle_show_archived_sessions(&mut self, cx: &mut Context<Self>) {
        let next = !self.active_connection().session_list.show_archived();
        for conn in &mut self.connections {
            conn.session_list.set_show_archived(next);
        }
        self.settings_store.settings_mut().show_archived_sessions = next;
        self.persist_settings(cx);
        self.refresh_sessions(cx);
    }

    pub(crate) fn resume_session(&mut self, session: SessionSummary, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        if self.active_connection().active_session_id.as_deref()
            == Some(session.session_id.as_str())
        {
            if self.active_session().viewed_subagent_id.is_some() {
                self.inspect_subagent(None, cx);
            }
            return;
        }
        // Instant in-memory switch if this session is already open!
        if self
            .active_connection()
            .open_sessions
            .contains_key(&session.session_id)
        {
            self.focus_open_session(&session.session_id, cx);
            return;
        }
        self.record_outgoing("session/resume", session.session_id.clone(), cx);
        let setup = self.session_setup.clone();
        let _ = self.active_connection().send(AgentRequest::ResumeSession {
            session_id: session.session_id,
            cwd: session.cwd,
            title: session.title,
            cursor: None,
            setup,
        });
        cx.notify();
    }

    pub(crate) fn fork_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        let cursor_id = self
            .active_connection()
            .open_sessions
            .get(&session_id)
            .and_then(|s| s.thread.read(cx).replay_cursor().map(str::to_string));
        let cwd = self
            .active_connection()
            .session_list
            .sessions()
            .iter()
            .find(|s| s.session_id == session_id)
            .map(|s| s.cwd.clone());
        self.record_outgoing("session/fork", session_id.clone(), cx);
        let setup = self.session_setup.clone();
        let _ = self.active_connection().send(AgentRequest::ForkSession {
            session_id,
            cwd,
            cursor_id,
            setup,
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
        if title.is_empty() || !self.active_connection().is_connected() {
            cx.notify();
            return;
        }
        self.record_outgoing("session/set_title", format!("{session_id} -> {title}"), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::SetSessionTitle { session_id, title });
        cx.notify();
    }

    pub(crate) fn cancel_rename_session(&mut self, cx: &mut Context<Self>) {
        self.renaming_session_id = None;
        cx.notify();
    }

    pub(crate) fn is_session_pinned(&self, session_id: &str) -> bool {
        let scope = self.active_connection().pin_scope_key();
        self.settings_store
            .settings()
            .is_session_pinned_for(&scope, session_id)
    }

    pub(crate) fn toggle_pin_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        let scope = self.active_connection().pin_scope_key();
        self.settings_store
            .settings_mut()
            .toggle_pin_session_for(&scope, &session_id);
        self.persist_settings(cx);
        cx.notify();
    }

    pub(crate) fn archive_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        self.record_outgoing("session/archive", session_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::ArchiveSession { session_id });
        cx.notify();
    }

    pub(crate) fn unarchive_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        self.record_outgoing("session/unarchive", session_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::UnarchiveSession { session_id });
        cx.notify();
    }

    pub(crate) fn submit_prompt_suggestion(&mut self, prompt: String, cx: &mut Context<Self>) {
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() || !self.active_connection().is_connected() {
            return;
        }
        if self.active_thread_entity().read(cx).is_running() {
            self.active_session_mut()
                .message_queue
                .enqueue(trimmed, Vec::new(), Vec::new());
            cx.notify();
        } else {
            self.dispatch_prompt(trimmed, Vec::new(), Vec::new(), cx);
            cx.notify();
        }
    }

    pub(crate) fn delete_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        self.record_outgoing("session/delete", session_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::DeleteSession { session_id });
        cx.notify();
    }

    pub(crate) fn attachment_label(&self) -> String {
        match self.active_session().attached_files.len() {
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
                        chat.active_session_mut().attached_files.extend(paths);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    pub(crate) fn remove_attached_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let files = &mut self.active_session_mut().attached_files;
        if index < files.len() {
            files.remove(index);
            cx.notify();
        }
    }
}
