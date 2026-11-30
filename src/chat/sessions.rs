//! Session, composer, subagent, queue, permission, and elicitation actions on [`ChatAI`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::{
    ClickEvent, ClipboardEntry, Context, ImageFormat, PathPromptOptions, Window,
    component::{ActiveTheme as _, ThemeMode, WindowExt as _},
};

use super::{ChatAI, ConnectionId};
use crate::{
    services::agent::{
        AgentRequest, ConfigOptionValueUi, ElicitationDecision, LlmProtocolUi, PermissionDecision,
        SessionSummary, SlashCommandUi,
    },
    settings::ThemePreference,
    theme::change_color_mode,
    thread::{
        AcpThread, ExportFormat, MAX_WORKSPACE_FILES, QueueEntryId, ThreadChange,
        export_thread_json, export_thread_markdown, scan_local_skills, scan_workspace_files,
        strip_at_file_query, suggested_export_filename,
    },
    ui::providers::open_providers_sheet,
};

static NEXT_CLIPBOARD_IMAGE_SEQ: AtomicU64 = AtomicU64::new(1);

fn clipboard_temp_dir() -> PathBuf {
    std::env::temp_dir().join("agentpool-rs-clipboard")
}

/// Write pasted clipboard image bytes atomically to a unique temporary file under `dir`.
pub(crate) fn save_clipboard_image_bytes(
    dir: &Path,
    format: ImageFormat,
    bytes: &[u8],
) -> anyhow::Result<PathBuf> {
    let seq = NEXT_CLIPBOARD_IMAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ext = format.extension();
    let path = dir.join(format!("pasted-{pid}-{seq}.{ext}"));
    crate::persistence::write_atomic(&path, bytes)?;
    Ok(path)
}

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
        if session.search_open {
            session.refresh_search_matches(cx);
        }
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

    pub(crate) fn cancel_subagent_in(
        &mut self,
        conn_id: ConnectionId,
        session_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(conn) = self.connection_by_id(conn_id) {
            conn.record_outgoing("session/cancel(subagent)", session_id.clone(), cx);
            let _ = conn.send(AgentRequest::CancelSubagent { session_id });
            cx.notify();
        }
    }

    /// Send a text prompt directly to a specific `(conn_id, session_id)` (used by pinned split panes).
    pub(crate) fn send_prompt_to_session(
        &mut self,
        conn_id: ConnectionId,
        session_id: String,
        content: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(conn) = self.connection_by_id_mut(conn_id) else {
            return;
        };
        if !conn.is_connected() {
            return;
        }
        if let Some(session) = conn.open_sessions.get(&session_id) {
            let change = session
                .thread
                .update(cx, |t, _| t.push_user_message(trimmed, Vec::new()));
            let count = session.thread.read(cx).entries().len();
            if session.viewed_subagent_id.is_none() {
                session.scroller.update(cx, |scroller, cx| match change {
                    ThreadChange::Appended(range) => {
                        scroller.append(range.len(), cx);
                    }
                    ThreadChange::Updated(ix) if ix < scroller.item_count() => {
                        scroller.remeasure_items(ix..ix + 1, cx);
                    }
                    ThreadChange::Reset => scroller.reset(count, cx),
                    _ => {}
                });
            }
        }
        conn.record_outgoing(
            "session/prompt",
            format!("{} chars ({session_id})", trimmed.len()),
            cx,
        );
        let _ = conn.send(AgentRequest::Prompt {
            session_id: Some(session_id),
            content: trimmed.to_string(),
            files: Vec::new(),
            skills: Vec::new(),
        });
        cx.notify();
    }

    pub(crate) fn toggle_compaction_in(
        &mut self,
        conn_id: ConnectionId,
        session_id: Option<&str>,
        scope: &str,
        entry_ix: usize,
        compaction_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.connection_by_id_mut(conn_id) else {
            return;
        };
        let session = match session_id {
            Some(sid) if conn.open_sessions.contains_key(sid) => {
                conn.open_sessions.get_mut(sid).expect("session exists")
            }
            _ => conn.active_session_mut(),
        };
        session
            .entry_view_state
            .toggle_compaction(scope, compaction_id);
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
        self.open_file_in_dock(path, None, line, window, cx);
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

        if !text.trim().is_empty() {
            self.active_session_mut().prompt_history.push(&text);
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn toggle_tool_call_in(
        &mut self,
        conn_id: ConnectionId,
        session_id: Option<&str>,
        scope: &str,
        entry_ix: usize,
        tool_call_id: &str,
        default_open: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.connection_by_id_mut(conn_id) else {
            return;
        };
        let session = match session_id {
            Some(sid) if conn.open_sessions.contains_key(sid) => {
                conn.open_sessions.get_mut(sid).expect("session exists")
            }
            _ => conn.active_session_mut(),
        };
        session
            .entry_view_state
            .toggle_tool_call(scope, tool_call_id, default_open);
        session.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn toggle_thinking_block_in(
        &mut self,
        conn_id: ConnectionId,
        session_id: Option<&str>,
        scope: &str,
        entry_ix: usize,
        chunk_ix: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.connection_by_id_mut(conn_id) else {
            return;
        };
        let session = match session_id {
            Some(sid) if conn.open_sessions.contains_key(sid) => {
                conn.open_sessions.get_mut(sid).expect("session exists")
            }
            _ => conn.active_session_mut(),
        };
        session
            .entry_view_state
            .toggle_thinking_block(scope, entry_ix, chunk_ix);
        session.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn open_debug_log_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_debug_log_dock(window, cx);
    }

    pub(crate) fn open_providers_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_connection().is_connected()
            && self.active_connection().capabilities.can_llm_providers
        {
            self.refresh_llm_providers(cx);
        }
        open_providers_sheet(cx.entity().clone(), window, cx);
    }

    #[allow(dead_code)]
    pub(crate) fn query_auth_status(&mut self, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected()
            || !self.active_connection().capabilities.can_auth_status
        {
            return;
        }
        self.record_outgoing("auth/status", "", cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::QueryAuthStatus);
    }

    pub(crate) fn query_session_status(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected()
            || !self.active_connection().capabilities.can_session_status
        {
            return;
        }
        self.record_outgoing("session/status", session_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::QuerySessionStatus { session_id });
    }

    #[allow(dead_code)]
    pub(crate) fn query_session_options(
        &mut self,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !self.active_connection().is_connected()
            || !self.active_connection().capabilities.can_session_options
        {
            return;
        }
        let cwd = self.active_connection().cwd.clone();
        let additional_directories = self.session_setup.additional_directories.clone();
        self.record_outgoing(
            "session/options",
            session_id.as_deref().unwrap_or("new"),
            cx,
        );
        let _ = self
            .active_connection()
            .send(AgentRequest::QuerySessionOptions {
                cwd,
                additional_directories,
                session_id,
            });
    }

    pub(crate) fn refresh_llm_providers(&mut self, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected()
            || !self.active_connection().capabilities.can_llm_providers
        {
            return;
        }
        self.record_outgoing("providers/list", "", cx);
        let _ = self.active_connection().send(AgentRequest::ListProviders);
    }

    pub(crate) fn set_llm_provider(
        &mut self,
        provider_id: String,
        api_type: LlmProtocolUi,
        base_url: String,
        headers: BTreeMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.active_connection().is_connected()
            || !self.active_connection().capabilities.can_llm_providers
        {
            return;
        }
        self.record_outgoing(
            "providers/set",
            format!("{provider_id} ({} -> {base_url})", api_type.wire_id()),
            cx,
        );
        let _ = self.active_connection().send(AgentRequest::SetProvider {
            provider_id,
            api_type,
            base_url,
            headers,
        });
        cx.notify();
    }

    pub(crate) fn disable_llm_provider(&mut self, provider_id: String, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected()
            || !self.active_connection().capabilities.can_llm_providers
        {
            return;
        }
        self.record_outgoing("providers/disable", provider_id.clone(), cx);
        let _ = self
            .active_connection()
            .send(AgentRequest::DisableProvider { provider_id });
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.narrow_auto_collapsed = false;
        self.sync_sidebar_dock_open(self.sidebar_open, window, cx);
        self.settings_store.settings_mut().sidebar_open = self.sidebar_open;
        self.persist_settings(cx);
        cx.notify();
    }

    pub(crate) fn open_transcript_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search_input = {
            let session = self.active_session_mut();
            session.search_open = true;
            session.refresh_search_matches(cx);
            session.search_input.clone()
        };
        search_input.update(cx, |input, cx| {
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn close_transcript_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search_input = {
            let session = self.active_session_mut();
            if !session.search_open {
                return;
            }
            session.search_open = false;
            session.search_query.clear();
            session.search_matches.clear();
            session.search_cursor = 0;
            session.search_input.clone()
        };
        search_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn update_transcript_search_query(
        &mut self,
        query: String,
        cx: &mut Context<Self>,
    ) {
        let scroll_target = {
            let session = self.active_session_mut();
            if session.search_query == query {
                return;
            }
            session.search_query = query;
            session.search_cursor = 0;
            session.refresh_search_matches(cx);
            session.active_search_entry_ix()
        };
        if let Some(entry_ix) = scroll_target {
            let scroller = self.active_session().scroller.clone();
            scroller.update(cx, |s, cx| {
                s.scroll_to_item(entry_ix, cx);
            });
        }
        cx.notify();
    }

    pub(crate) fn step_transcript_search(&mut self, forward: bool, cx: &mut Context<Self>) {
        let scroll_target = {
            let session = self.active_session_mut();
            let count = session.search_matches.len();
            if count == 0 {
                return;
            }
            session.search_cursor = if forward {
                (session.search_cursor + 1) % count
            } else if session.search_cursor == 0 {
                count - 1
            } else {
                session.search_cursor - 1
            };
            session.active_search_entry_ix()
        };
        if let Some(entry_ix) = scroll_target {
            let scroller = self.active_session().scroller.clone();
            scroller.update(cx, |s, cx| {
                s.scroll_to_item(entry_ix, cx);
            });
        }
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
        let cwd = self.active_connection().cwd.clone();
        self.new_session_in_dir(cwd, cx);
    }

    /// Start a new ACP v2 session in a specific working directory (used by top-level New Session
    /// and per-folder `+` buttons in the grouped Sessions sidebar).
    pub(crate) fn new_session_in_dir(&mut self, cwd: PathBuf, cx: &mut Context<Self>) {
        if !self.active_connection().is_connected() {
            return;
        }
        self.record_outgoing("session/new", cwd.display().to_string(), cx);
        let setup = self.session_setup.clone();
        let _ = self.active_connection().send(AgentRequest::NewSession {
            cwd: Some(cwd),
            setup,
            delegation_id: None,
        });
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
        let show_archived = {
            let conn = self.active_connection_mut();
            let show_archived = conn.session_list.show_archived();
            conn.session_list.set_loading(true);
            show_archived
        };
        self.record_outgoing("session/list", "all", cx);
        let _ = self.active_connection().send(AgentRequest::ListSessions {
            filter_cwd: false,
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
        let show_archived = {
            let conn = self.active_connection_mut();
            let show_archived = conn.session_list.show_archived();
            conn.session_list.set_loading(true);
            show_archived
        };
        self.record_outgoing("session/list", "next page", cx);
        let _ = self.active_connection().send(AgentRequest::ListSessions {
            filter_cwd: false,
            cursor: Some(cursor),
            show_archived,
        });
        cx.notify();
    }

    pub(crate) fn session_grouping(&self) -> crate::settings::SessionGrouping {
        self.settings_store.settings().session_grouping
    }

    pub(crate) fn toggle_session_grouping(&mut self, cx: &mut Context<Self>) {
        use crate::settings::SessionGrouping;
        let next = match self.settings_store.settings().session_grouping {
            SessionGrouping::ByDirectory => SessionGrouping::Flat,
            SessionGrouping::Flat => SessionGrouping::ByDirectory,
        };
        self.settings_store.settings_mut().session_grouping = next;
        self.persist_settings(cx);
        cx.notify();
    }

    pub(crate) fn toggle_dir_group_collapsed(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let key = crate::thread::normalize_dir_key(&dir);
        let now_collapsed = !self.active_connection().collapsed_dir_groups.contains(&key);
        for conn in &mut self.connections {
            if now_collapsed {
                conn.collapsed_dir_groups.insert(key.clone());
            } else {
                conn.collapsed_dir_groups.remove(&key);
            }
        }
        let mut persisted: Vec<PathBuf> = self
            .active_connection()
            .collapsed_dir_groups
            .iter()
            .cloned()
            .collect();
        persisted.sort();
        self.settings_store.settings_mut().collapsed_dir_groups = persisted;
        self.persist_settings(cx);
        cx.notify();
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
            0 => "Attach or drop files".to_string(),
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        }
    }

    /// Append one or more file paths to the active session's composer attachments,
    /// skipping duplicates while preserving order.
    pub(crate) fn attach_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let files = &mut self.active_session_mut().attached_files;
        let mut changed = false;
        for path in paths {
            if !files.contains(&path) {
                files.push(path);
                changed = true;
            }
        }
        if changed {
            cx.notify();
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
                        chat.attach_files(paths, cx);
                    });
                });
            }
        })
        .detach();
    }

    /// Attach images or file paths currently on the OS clipboard to the active composer.
    ///
    /// Returns `true` if at least one file path or image was found on the clipboard.
    pub(crate) fn paste_clipboard_attachment(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };

        let mut file_paths: Vec<PathBuf> = Vec::new();
        let mut images: Vec<(ImageFormat, Vec<u8>)> = Vec::new();

        for entry in item.into_entries() {
            match entry {
                ClipboardEntry::ExternalPaths(ext) => {
                    file_paths.extend(ext.paths().iter().cloned());
                }
                ClipboardEntry::Image(img) => {
                    if !img.bytes().is_empty() {
                        images.push((img.format(), img.bytes().to_vec()));
                    }
                }
                ClipboardEntry::String(_) => {}
            }
        }

        let had_attachment = !file_paths.is_empty() || !images.is_empty();
        if !file_paths.is_empty() {
            self.attach_files(file_paths, cx);
        }

        if !images.is_empty() {
            let dir = clipboard_temp_dir();
            cx.spawn(async move |this, cx| {
                let save_result: anyhow::Result<Vec<PathBuf>> = cx
                    .background_executor()
                    .spawn(async move {
                        let mut saved = Vec::with_capacity(images.len());
                        for (format, bytes) in images {
                            saved.push(save_clipboard_image_bytes(&dir, format, &bytes)?);
                        }
                        Ok(saved)
                    })
                    .await;

                cx.update(|cx| {
                    let _ = this.update(cx, |chat, cx| match save_result {
                        Ok(paths) => chat.attach_files(paths, cx),
                        Err(err) => {
                            chat.active_connection_mut().last_error =
                                Some(format!("Failed to paste clipboard image: {err}"));
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
        }

        had_attachment
    }

    pub(crate) fn on_paste_clipboard_attachment(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.paste_clipboard_attachment(cx);
    }

    pub(crate) fn remove_attached_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let files = &mut self.active_session_mut().attached_files;
        if index < files.len() {
            files.remove(index);
            cx.notify();
        }
    }

    /// Navigate backward through per-session submitted prompt history (`Up` arrow).
    /// Returns `true` if handled (i.e. composer was empty or already browsing history).
    pub(crate) fn composer_history_prev(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let current = self.active_session().text_input.read(cx).text().to_string();
        let Some(prev) = self.active_session_mut().prompt_history.prev(&current) else {
            return false;
        };
        self.apply_composer_history_text(&prev, window, cx);
        true
    }

    /// Navigate forward through per-session submitted prompt history (`Down` arrow).
    /// Returns `true` if handled (i.e. currently browsing history).
    pub(crate) fn composer_history_next(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(next) = self.active_session_mut().prompt_history.next() else {
            return false;
        };
        self.apply_composer_history_text(&next, window, cx);
        true
    }

    fn apply_composer_history_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.active_session().text_input.clone();
        self.active_session_mut().history_applying = true;
        input.update(cx, |ta, cx| {
            ta.set_value(text, window, cx);
            ta.focus(window, cx);
        });
        self.active_session_mut().history_applying = false;
        cx.notify();
    }

    /// Open a skill's `SKILL.md` file in the docked read-only syntax-highlighted `Editor`.
    pub(crate) fn inspect_skill_file(
        &mut self,
        skill_name: &str,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.close_sheet(cx);
        let title = format!("Skill: {skill_name} — SKILL.md");
        self.open_file_in_dock(path, Some(title), None, window, cx);
    }

    /// Force a fresh off-thread scan of workspace files and local skills for the active `cwd`.
    pub(crate) fn force_rescan_workspace_and_skills(&mut self, cx: &mut Context<Self>) {
        self.active_connection_mut().workspace_files_cwd = None;
        self.ensure_workspace_files_scanned(cx);
    }

    /// Kick off an off-thread workspace file & local skills scan if needed,
    /// using the active session's own `cwd` (falling back to the connection default `cwd`).
    pub(crate) fn ensure_workspace_files_scanned(&mut self, cx: &mut Context<Self>) {
        let conn_id = self.active_connection_id;
        let target_cwd = self.active_connection().active_session_cwd(cx);
        {
            let conn = self.active_connection_mut();
            if conn.workspace_files_cwd.as_ref() == Some(&target_cwd) {
                return;
            }
            conn.workspace_files.clear();
            conn.local_skills.clear();
            conn.workspace_files_cwd = Some(target_cwd.clone());
            conn.workspace_files_scanning = true;
        }

        let scan_cwd = target_cwd.clone();
        cx.spawn(async move |this, cx| {
            let (files, skills) = cx
                .background_executor()
                .spawn(async move {
                    let files = scan_workspace_files(&scan_cwd, MAX_WORKSPACE_FILES);
                    let skills = scan_local_skills(&scan_cwd);
                    (files, skills)
                })
                .await;
            cx.update(|cx| {
                let _ = this.update(cx, |chat, cx| {
                    let current_cwd = chat
                        .connection_by_id(conn_id)
                        .map(|c| c.active_session_cwd(cx));
                    if let Some(conn) = chat.connection_by_id_mut(conn_id) {
                        // A newer scan for another cwd may be running: only the scan that
                        // matches the cwd it was started for may clear the flag.
                        if conn.workspace_files_cwd.as_ref() == Some(&target_cwd) {
                            conn.workspace_files_scanning = false;
                        }
                        if current_cwd.as_ref() == Some(&target_cwd) {
                            conn.workspace_files = files;
                            conn.local_skills = skills;
                            conn.workspace_files_cwd = Some(target_cwd);
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
    }

    /// Complete an `@file` mention: strip `@query` from the composer and attach the chosen file.
    pub(crate) fn select_at_file_mention(
        &mut self,
        at_byte_pos: usize,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let full_path = self.active_connection().active_session_cwd(cx).join(&rel_path);
        let input = self.active_session().text_input.clone();
        let current = input.read(cx).text().to_string();
        let stripped = strip_at_file_query(&current, at_byte_pos);
        let next_text = if stripped.is_empty() {
            String::new()
        } else {
            format!("{stripped} ")
        };
        input.update(cx, |ta, cx| {
            ta.set_value(&next_text, window, cx);
            ta.focus(window, cx);
        });
        self.active_session_mut().at_autocomplete_dismissed = true;
        self.attach_files(vec![full_path], cx);
        cx.notify();
    }

    /// Export the currently viewed thread (root session or inspected subagent) to a user-chosen file.
    pub(crate) fn export_active_transcript(
        &mut self,
        format: ExportFormat,
        cx: &mut Context<Self>,
    ) {
        let active = self.active_session();
        let root_thread = active.thread.read(cx);
        let viewed = active.viewed_thread(root_thread);
        let export_data = Self::serialize_thread_for_export(viewed, format);
        self.prompt_and_write_export(format, export_data, cx);
    }

    /// Export a specific open session's root thread to a user-chosen file.
    pub(crate) fn export_session_transcript(
        &mut self,
        session_id: &str,
        format: ExportFormat,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.open_session(session_id) else {
            return;
        };
        let thread = open.thread.read(cx);
        let export_data = Self::serialize_thread_for_export(thread, format);
        self.prompt_and_write_export(format, export_data, cx);
    }

    fn serialize_thread_for_export(
        thread: &AcpThread,
        format: ExportFormat,
    ) -> anyhow::Result<(String, Vec<u8>)> {
        let suggested = suggested_export_filename(thread, format);
        let content = match format {
            ExportFormat::Markdown => export_thread_markdown(thread),
            ExportFormat::Json => export_thread_json(thread)?,
        };
        Ok((suggested, content.into_bytes()))
    }

    fn prompt_and_write_export(
        &mut self,
        format: ExportFormat,
        export_data: anyhow::Result<(String, Vec<u8>)>,
        cx: &mut Context<Self>,
    ) {
        let (suggested_name, bytes) = match export_data {
            Ok(data) => data,
            Err(err) => {
                self.active_connection_mut().last_error =
                    Some(format!("Failed to prepare transcript export: {err}"));
                cx.notify();
                return;
            }
        };

        let cwd = self.active_connection().active_session_cwd(cx);
        let path_rx = cx.prompt_for_new_path(&cwd, Some(&suggested_name));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest))) = path_rx.await else {
                return;
            };
            let dest_for_log = dest.clone();
            let write_res = cx
                .background_executor()
                .spawn(async move { crate::persistence::write_atomic(&dest, &bytes) })
                .await;

            cx.update(|cx| {
                let _ = this.update(cx, |chat, cx| match write_res {
                    Ok(()) => {
                        chat.record_outgoing(
                            "export",
                            format!("{} -> {}", format.label(), dest_for_log.display()),
                            cx,
                        );
                        cx.notify();
                    }
                    Err(err) => {
                        chat.active_connection_mut().last_error =
                            Some(format!("Failed to export transcript: {err}"));
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_clipboard_image_bytes_writes_unique_files_with_format_extension() {
        let dir = std::env::temp_dir().join(format!(
            "agentpool-rs-clipboard-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let p1 = save_clipboard_image_bytes(&dir, ImageFormat::Png, b"\x89PNG\r\n\x1a\n")
            .expect("write png");
        let p2 = save_clipboard_image_bytes(&dir, ImageFormat::Webp, b"RIFFWEBP")
            .expect("write webp");

        assert_ne!(p1, p2);
        assert_eq!(p1.extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(p2.extension().and_then(|e| e.to_str()), Some("webp"));
        assert_eq!(std::fs::read(&p1).expect("read png"), b"\x89PNG\r\n\x1a\n");
        assert_eq!(std::fs::read(&p2).expect("read webp"), b"RIFFWEBP");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
