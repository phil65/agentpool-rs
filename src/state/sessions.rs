//! Session lifecycle, composer input, queues, permissions, auth, and elicitation actions.

use std::collections::BTreeMap;
use std::path::PathBuf;

use agentpool_core::{
    completion::match_slash_commands,
    delegation::ConnectionId,
    services::agent::{
        AgentRequest, ConfigOptionValueUi, ElicitationDecision, ElicitationField,
        ElicitationFieldKind, ElicitationModeUi, ElicitationValue, PermissionDecision,
        PromptSuggestionUi, SlashCommandUi,
        elicitation_validation::{check_choice_count, parse_freeform},
        spawn_terminal_auth,
    },
    thread::{
        QueueEntryId, ThreadEntry, extract_at_file_query, match_workspace_files,
        strip_at_file_query,
    },
};
use rune::{Key, KeyEvent, TextEdit};

use super::{AppState, PaneTarget, VoiceState, WorkspaceTab};
use crate::speech::MicRecorder;

impl AppState {
    // -------------------------------------------------------------------------
    // Sessions & composer actions
    // -------------------------------------------------------------------------

    pub fn create_new_session(&mut self) {
        let mut setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        for (id, value) in &self.active_connection().model_defaults {
            if let Some((_, current)) = setup
                .initial_config_options
                .iter_mut()
                .find(|(key, _)| key == id)
            {
                *current = value.clone();
            } else {
                setup
                    .initial_config_options
                    .push((id.clone(), value.clone()));
            }
        }
        let cwd = self.active_connection().cwd.clone();
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/new", cwd.display().to_string());
        conn.send(AgentRequest::NewSession {
            cwd: Some(cwd),
            setup,
            delegation_id: None,
        });
    }

    /// The request that loads `session_id` on `conn`, in the session's own folder and with
    /// the setup of the connection's profile.
    pub(super) fn resume_request(
        &self,
        conn: &super::ConnectionState,
        session_id: &str,
    ) -> AgentRequest {
        let mut setup = self.session_setup_for_profile(conn.active_profile_id.as_deref());
        // A saved default is for new sessions; resuming keeps the session's own model.
        setup.initial_config_options.clear();
        let summary = conn.session_list.find(session_id);
        let open = conn.open_sessions.get(session_id);
        let cwd = open
            .and_then(|s| s.thread.cwd())
            .or(summary.map(|s| s.cwd.as_path()))
            .unwrap_or(&conn.cwd)
            .to_path_buf();
        AgentRequest::ResumeSession {
            session_id: session_id.to_string(),
            cwd,
            title: summary
                .and_then(|s| s.title.as_deref())
                .or(open.and_then(|s| s.thread.title()))
                .map(str::to_string),
            cursor: None,
            setup,
        }
    }

    /// Load an open session that is on screen now, if the agent does not have it any more.
    pub(super) fn load_lost_session(&mut self, connection_id: ConnectionId, session_id: &str) {
        let conn = self.connections.iter().find(|c| c.id == connection_id);
        let lost = |c: &&super::ConnectionState| {
            c.is_connected()
                && c.open_sessions
                    .get(session_id)
                    .is_some_and(|s| s.needs_resume)
        };
        let Some(conn) = conn.filter(lost) else {
            return;
        };
        let request = self.resume_request(conn, session_id);
        if let Some(conn) = self.connection_mut(connection_id) {
            conn.record_outgoing("session/resume", session_id);
            conn.send(request);
            if let Some(session) = conn.open_sessions.get_mut(session_id) {
                session.needs_resume = false;
            }
        }
    }

    pub fn resume_or_switch_session(&mut self, session_id: &str) {
        if self
            .active_connection()
            .open_sessions
            .contains_key(session_id)
        {
            self.load_lost_session(self.active_connection_id, session_id);
            let conn = self.active_connection_mut();
            conn.active_session_id = Some(session_id.to_string());
            if let Some(s) = conn.open_sessions.get_mut(session_id) {
                s.has_unread = false;
                s.viewed_subagent_id = None;
            }
            self.sync_focused_pane_from_active();
            self.sync_workspace_mcp_snapshot();
            return;
        }
        let request = self.resume_request(self.active_connection(), session_id);
        let summary = self.active_connection().session_list.find(session_id);
        let title = summary.and_then(|s| s.title.clone());
        let cwd = summary.map(|s| s.cwd.clone());
        let conn = self.active_connection_mut();
        let caps = conn.capabilities.clone();
        let connected = conn.is_connected();
        let placeholder = conn
            .open_sessions
            .entry(session_id.to_string())
            .or_insert_with(|| super::OpenSessionState::to_load(session_id, caps, cwd, connected));
        if connected {
            placeholder.thread.apply_event(
                &agentpool_core::services::agent::AgentEvent::SessionResuming {
                    session_id: session_id.to_string(),
                    title,
                },
            );
        }
        conn.active_session_id = Some(session_id.to_string());
        // Otherwise it is loaded as soon as the agent is connected.
        if connected {
            conn.record_outgoing("session/resume", session_id);
            conn.send(request);
        }
        let cid = self.active_connection_id;
        self.set_active_session_tab(cid, Some(session_id.to_string()), None);
        self.follow_session_folder();
    }

    pub fn close_session(&mut self, session_id: &str) {
        let cid = self.active_connection_id;
        let conn = self.active_connection_mut();
        if conn.open_sessions.len() <= 1 {
            return;
        }
        conn.remove_open_session(session_id);
        conn.record_outgoing("session/close", session_id);
        conn.send(AgentRequest::CloseSession {
            session_id: session_id.to_string(),
        });
        self.on_session_removed_in_workspace(cid, session_id);
        self.on_delegation_session_closed(cid, session_id);
        self.sync_workspace_mcp_snapshot();
    }

    pub fn fork_active_session(&mut self) {
        if !self.can_fork_active_session() {
            return;
        }
        let Some(sid) = self.active_connection().active_session_id.clone() else {
            return;
        };
        let cwd = self.active_connection().active_session_cwd();
        let setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/fork", &sid);
        conn.send(AgentRequest::ForkSession {
            session_id: sid,
            cwd: Some(cwd),
            cursor_id: None,
            setup,
        });
    }

    pub fn fork_session_at_cursor(&mut self, target: &PaneTarget, cursor_id: String) {
        if !target.is_connected(self) {
            return;
        }
        let conn = target.connection(self);
        if !conn.capabilities.can_fork_session {
            return;
        }
        let session = target.session(self);
        if session.thread.is_running() || session.thread.is_replaying() {
            return;
        }
        let Some(sid) = target.effective_session_id(self).map(str::to_string) else {
            return;
        };
        let cwd = target.cwd(self);
        let setup = self.session_setup_for_profile(conn.active_profile_id.as_deref());
        let conn = target.connection_mut(self);
        conn.record_outgoing("session/fork", format!("{sid} @ {cursor_id}"));
        conn.send(AgentRequest::ForkSession {
            session_id: sid,
            cwd: Some(cwd),
            cursor_id: Some(cursor_id),
            setup,
        });
    }

    pub fn rewind_session_to_cursor(&mut self, target: &PaneTarget, cursor_id: String) {
        if !target.is_connected(self) {
            return;
        }
        let session = target.session(self);
        if session.thread.is_running() || session.thread.is_replaying() {
            return;
        }
        let Some(sid) = target.effective_session_id(self).map(str::to_string) else {
            return;
        };
        let conn = target.connection_mut(self);
        conn.record_outgoing("session/rewind", format!("{sid} @ {cursor_id}"));
        conn.send(AgentRequest::RewindSession {
            session_id: sid,
            cursor_id,
        });
    }

    pub fn can_fork_active_session(&self) -> bool {
        let conn = self.active_connection();
        conn.is_connected()
            && conn.capabilities.can_fork_session
            && conn.active_session_id.is_some()
            && !conn.active_session().thread.is_running()
            && !conn.active_session().thread.is_replaying()
            && conn
                .active_session()
                .thread
                .entries()
                .iter()
                .any(|entry| matches!(entry, ThreadEntry::User(_)))
    }

    pub fn is_session_pinned(&self, connection_id: ConnectionId, session_id: &str) -> bool {
        let Some(conn) = self.connections.iter().find(|c| c.id == connection_id) else {
            return false;
        };
        let scope = conn.agent_scope_key();
        self.settings_store
            .settings()
            .is_session_pinned_for(&scope, session_id)
    }

    pub fn toggle_pin_session(&mut self, connection_id: ConnectionId, session_id: &str) {
        let Some(conn) = self.connections.iter().find(|c| c.id == connection_id) else {
            return;
        };
        let scope = conn.agent_scope_key();
        let pinned = self
            .settings_store
            .settings_mut()
            .toggle_pin_session_for(&scope, session_id);
        self.persist_settings();
        self.toast = Some(if pinned {
            "Pinned session".into()
        } else {
            "Unpinned session".into()
        });
    }

    pub fn begin_rename_session(&mut self, session_id: &str, current_title: &str) {
        self.renaming_session_id = Some(session_id.to_string());
        let mut edit = TextEdit::new(current_title);
        edit.focused = true;
        self.rename_input = edit;
    }

    pub fn commit_rename_session(&mut self) {
        let Some(sid) = self.renaming_session_id.take() else {
            return;
        };
        let title = self.rename_input.text.trim().to_string();
        if title.is_empty() {
            return;
        }
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/set_title", format!("{sid} -> {title}"));
        conn.send(AgentRequest::SetSessionTitle {
            session_id: sid,
            title,
        });
    }

    pub fn archive_session(&mut self, session_id: &str, archive: bool) {
        let conn = self.active_connection_mut();
        if archive {
            conn.record_outgoing("session/archive", session_id);
            conn.send(AgentRequest::ArchiveSession {
                session_id: session_id.to_string(),
            });
        } else {
            conn.record_outgoing("session/unarchive", session_id);
            conn.send(AgentRequest::UnarchiveSession {
                session_id: session_id.to_string(),
            });
        }
    }

    pub fn delete_session(&mut self, session_id: &str) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/delete", session_id);
        conn.send(AgentRequest::DeleteSession {
            session_id: session_id.to_string(),
        });
    }

    pub fn toggle_show_archived(&mut self) {
        let next = !self.settings_store.settings().show_archived_sessions;
        self.settings_store.settings_mut().show_archived_sessions = next;
        self.persist_settings();
        for conn in &mut self.connections {
            conn.session_list.set_show_archived(next);
            if conn.is_connected() {
                conn.send(AgentRequest::ListSessions {
                    filter_cwd: conn.session_list.filter_cwd(),
                    cursor: None,
                    show_archived: next,
                });
            }
        }
    }

    /// Ask for the next page of the sessions of `connection_id`.
    pub fn load_more_sessions(&mut self, connection_id: ConnectionId) {
        let Some(conn) = self.connection_mut(connection_id) else {
            return;
        };
        let Some(cursor) = conn.session_list.next_cursor().map(str::to_string) else {
            return;
        };
        conn.record_outgoing("session/list", "next page");
        conn.send(AgentRequest::ListSessions {
            filter_cwd: conn.session_list.filter_cwd(),
            cursor: Some(cursor),
            show_archived: conn.session_list.show_archived(),
        });
    }

    pub fn toggle_filter_cwd(&mut self) {
        let next = !self.settings_store.settings().filter_sessions_by_cwd;
        self.settings_store.settings_mut().filter_sessions_by_cwd = next;
        self.persist_settings();
        for conn in &mut self.connections {
            conn.session_list.set_filter_cwd(next);
            if conn.is_connected() {
                conn.send(AgentRequest::ListSessions {
                    filter_cwd: next,
                    cursor: None,
                    show_archived: conn.session_list.show_archived(),
                });
            }
        }
        self.toast = Some(if next {
            "Showing sessions in current folder only".into()
        } else {
            "Showing sessions across all folders".into()
        });
    }

    pub fn attach_files_for(&mut self, target: &PaneTarget, paths: Vec<PathBuf>) {
        let session = target.session_mut(self);
        let mut added = 0usize;
        for p in paths {
            if !session.attached_files.contains(&p) {
                session.attached_files.push(p);
                added += 1;
            }
        }
        if added > 0 {
            self.toast = Some(if added == 1 {
                "Attached 1 file".into()
            } else {
                format!("Attached {added} files")
            });
        }
    }

    pub fn toggle_voice_recording(&mut self) {
        let prev = std::mem::replace(&mut self.voice_state, VoiceState::Idle);
        match prev {
            VoiceState::Idle => match MicRecorder::start() {
                Ok(rec) => {
                    self.voice_target = Some(self.focused_pane_target());
                    self.voice_state = VoiceState::Recording(rec);
                    self.toast = Some("Recording audio… click Stop to transcribe".into());
                }
                Err(err) => {
                    self.voice_state = VoiceState::Idle;
                    self.toast = Some(err);
                }
            },
            VoiceState::Recording(rec) => {
                let settings = self.settings_store.settings().speech.clone();
                let conn = match &self.voice_target {
                    Some(target) => target.connection(self),
                    None => self.active_connection(),
                };
                let attach_as_audio =
                    conn.capabilities.prompt.audio && settings.endpoint_url.trim().is_empty();
                if let Some(rt) = &self.runtime {
                    self.voice_state = VoiceState::Transcribing;
                    self.toast = Some(if attach_as_audio {
                        "Saving audio clip…".into()
                    } else {
                        "Transcribing voice input…".into()
                    });
                    rt.finish_voice_recording(rec, settings, attach_as_audio);
                } else {
                    let _ = rec.stop();
                    self.voice_state = VoiceState::Idle;
                }
            }
            VoiceState::Transcribing => {
                self.voice_state = VoiceState::Transcribing;
            }
        }
    }

    /// Handle keyboard navigation inside the composer (`Up`/`Down`/`Tab`/`Enter`/`Escape`
    /// for `/slash` & `@file` popups and `Up`/`Down` for submitted `PromptHistory`).
    #[cfg(test)]
    pub fn handle_composer_key(&mut self, ev: &KeyEvent) -> bool {
        let target = self.focused_pane_target();
        self.handle_composer_key_for(&target, ev)
    }

    pub fn handle_composer_key_for(&mut self, target: &PaneTarget, ev: &KeyEvent) -> bool {
        let slash_matches = self.slash_matches_for(target);
        if !slash_matches.is_empty() {
            let count = slash_matches.len();
            match ev.key {
                Key::Down => {
                    let sess = target.session_mut(self);
                    sess.completion_index = (sess.completion_index + 1) % count;
                    return true;
                }
                Key::Up => {
                    let sess = target.session_mut(self);
                    sess.completion_index =
                        sess.completion_index.checked_sub(1).unwrap_or(count - 1);
                    return true;
                }
                Key::Tab | Key::Enter => {
                    let ix = target.session(self).completion_index.min(count - 1);
                    let chosen = slash_matches[ix].clone();
                    self.select_slash_command_for(target, &chosen);
                    target.session_mut(self).completion_index = 0;
                    return true;
                }
                Key::Escape => {
                    target.session_mut(self).slash_dismissed = true;
                    return true;
                }
                _ => {}
            }
        }

        if let Some((at_pos, files)) = self.at_file_matches_for(target)
            && !files.is_empty()
        {
            let count = files.len();
            match ev.key {
                Key::Down => {
                    let sess = target.session_mut(self);
                    sess.completion_index = (sess.completion_index + 1) % count;
                    return true;
                }
                Key::Up => {
                    let sess = target.session_mut(self);
                    sess.completion_index =
                        sess.completion_index.checked_sub(1).unwrap_or(count - 1);
                    return true;
                }
                Key::Tab | Key::Enter => {
                    let ix = target.session(self).completion_index.min(count - 1);
                    let chosen = files[ix].clone();
                    self.select_at_file_for(target, at_pos, chosen);
                    target.session_mut(self).completion_index = 0;
                    return true;
                }
                Key::Escape => {
                    target.session_mut(self).at_dismissed = true;
                    return true;
                }
                _ => {}
            }
        }

        match ev.key {
            Key::Up => {
                let sess = target.session_mut(self);
                if let Some(prev) = sess.prompt_history.prev(&sess.composer.text) {
                    sess.composer = TextEdit::new(prev);
                    sess.composer.focused = true;
                    return true;
                }
                false
            }
            Key::Down => {
                let sess = target.session_mut(self);
                if let Some(next) = sess.prompt_history.next() {
                    sess.composer = TextEdit::new(next);
                    sess.composer.focused = true;
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    pub fn inspect_subagent(&mut self, subagent_id: Option<String>) {
        let target = self.focused_pane_target();
        self.inspect_subagent_for(&target, subagent_id);
    }

    pub fn inspect_subagent_for(&mut self, target: &PaneTarget, subagent_id: Option<String>) {
        if let Some(group) = self.workspace.pane_mut(target.pane_id)
            && let Some(WorkspaceTab::Session {
                subagent_id: tab_sub,
                ..
            }) = group.active_tab_mut()
        {
            *tab_sub = subagent_id.clone();
        }
        let is_focused = target.pane_id == self.workspace.focused_pane;
        let session = target.session_mut(self);
        if is_focused {
            session.viewed_subagent_id = subagent_id.clone();
        }
        session.recompute_search_for(subagent_id.as_deref());
    }

    pub fn cancel_subagent_for(&mut self, target: &PaneTarget, subagent_id: String) {
        let conn = target.connection_mut(self);
        conn.record_outgoing("session/cancel", format!("subagent {subagent_id}"));
        conn.send(AgentRequest::CancelSubagent {
            session_id: subagent_id,
        });
    }

    pub fn cancel_tool_call_for(&mut self, target: &PaneTarget, tool_call_id: String) {
        let sid = target.effective_session_id(self).map(str::to_string);
        let conn = target.connection_mut(self);
        conn.record_outgoing("tool_call/cancel", &tool_call_id);
        conn.send(AgentRequest::CancelToolCall {
            session_id: sid,
            tool_call_id,
        });
    }

    pub fn cancel_terminal_for(&mut self, target: &PaneTarget, terminal_id: String) {
        let sid = target.effective_session_id(self).map(str::to_string);
        let conn = target.connection_mut(self);
        conn.record_outgoing("terminal/cancel", &terminal_id);
        conn.send(AgentRequest::CancelTerminal {
            session_id: sid,
            terminal_id,
        });
    }

    pub fn slash_matches_for(&self, target: &PaneTarget) -> Vec<SlashCommandUi> {
        let conn = target.connection(self);
        let session = target.session(self);
        if session.slash_dismissed || !conn.is_connected() {
            return Vec::new();
        }
        match_slash_commands(
            &session.composer.text,
            session.thread.available_commands(),
            8,
        )
    }

    pub fn at_file_matches_for(&self, target: &PaneTarget) -> Option<(usize, Vec<String>)> {
        let conn = target.connection(self);
        let session = target.session(self);
        if session.at_dismissed || !conn.is_connected() || *conn.scanned_cwd() != target.cwd(self) {
            return None;
        }
        let (at_pos, query) = extract_at_file_query(&session.composer.text)?;
        let matches: Vec<String> = match_workspace_files(&conn.workspace_files, query, 8)
            .into_iter()
            .map(str::to_string)
            .collect();
        if matches.is_empty() {
            None
        } else {
            Some((at_pos, matches))
        }
    }

    pub fn select_slash_command_for(&mut self, target: &PaneTarget, cmd: &SlashCommandUi) {
        if cmd.is_skill {
            let session = target.session_mut(self);
            if !session.selected_skills.contains(&cmd.name) {
                session.selected_skills.push(cmd.name.clone());
            }
            session.composer = TextEdit::new("");
            session.slash_dismissed = true;
        } else {
            let next = if cmd.input_hint.is_some() {
                format!("/{} ", cmd.name)
            } else {
                format!("/{}", cmd.name)
            };
            let session = target.session_mut(self);
            session.composer = TextEdit::new(next);
            session.slash_dismissed = true;
        }
    }

    pub fn select_at_file_for(&mut self, target: &PaneTarget, at_pos: usize, rel_path: String) {
        let cwd = target.cwd(self);
        let full = cwd.join(&rel_path);
        let session = target.session_mut(self);
        if !session.attached_files.contains(&full) {
            session.attached_files.push(full);
        }
        let stripped = strip_at_file_query(&session.composer.text, at_pos);
        session.composer = TextEdit::new(stripped);
        session.at_dismissed = true;
    }

    pub fn submit_prompt_for(&mut self, target: &PaneTarget) {
        // Apply top autocomplete match on Enter if active
        if let Some(top) = self.slash_matches_for(target).first().cloned() {
            self.select_slash_command_for(target, &top);
            return;
        }
        if let Some((at_pos, files)) = self.at_file_matches_for(target)
            && let Some(first) = files.into_iter().next()
        {
            self.select_at_file_for(target, at_pos, first);
            return;
        }

        if !target.is_connected(self) {
            return;
        }

        let (text, files, skills, is_running) = {
            let session = target.session_mut(self);
            let text = session.composer.text.trim().to_string();
            if text.is_empty()
                && session.attached_files.is_empty()
                && session.selected_skills.is_empty()
            {
                return;
            }
            let files = std::mem::take(&mut session.attached_files);
            let skills = std::mem::take(&mut session.selected_skills);
            session.composer = TextEdit::new("");
            session.slash_dismissed = false;
            session.at_dismissed = false;
            if !text.is_empty() {
                session.prompt_history.push(&text);
            }
            let is_running = session.thread.is_running();
            (text, files, skills, is_running)
        };

        if is_running {
            target
                .session_mut(self)
                .message_queue
                .enqueue(text, files, skills);
        } else {
            self.dispatch_prompt_for(target, text, files, skills);
        }
    }

    pub fn submit_prompt_suggestion_for(
        &mut self,
        target: &PaneTarget,
        suggestion: PromptSuggestionUi,
    ) {
        if !target.is_connected(self) {
            return;
        }
        if suggestion.raw_blocks.is_empty() && !suggestion.has_resources() {
            self.dispatch_prompt_for(target, suggestion.label, Vec::new(), Vec::new());
            return;
        }
        let target_sid = target.effective_session_id(self).map(str::to_string);
        let summary = suggestion.display_summary();
        let (bubble_text, bubble_files) = if suggestion.label.is_empty() {
            (summary.clone(), Vec::new())
        } else {
            (suggestion.label, suggestion.resource_files)
        };
        target
            .session_mut(self)
            .thread
            .push_user_message(&bubble_text, bubble_files);
        let log_summary = if summary.chars().count() > 60 {
            format!("{}…", summary.chars().take(59).collect::<String>())
        } else {
            summary.clone()
        };
        let conn = target.connection_mut(self);
        conn.record_outgoing("session/prompt", log_summary);
        conn.send(AgentRequest::PromptBlocks {
            session_id: target_sid,
            fallback_content: summary,
            raw_blocks: suggestion.raw_blocks,
            idempotency_key: None,
        });
    }

    pub fn retry_failed_prompt_for(&mut self, target: &PaneTarget) {
        if !target.is_connected(self) {
            return;
        }
        let Some(retry) = target.connection_mut(self).failed_prompt.take() else {
            return;
        };
        let conn = target.connection_mut(self);
        conn.last_error = None;
        conn.record_outgoing("session/prompt (retry)", &retry.idempotency_key);
        conn.send(AgentRequest::PromptBlocks {
            session_id: Some(retry.session_id),
            fallback_content: retry.fallback_content,
            raw_blocks: retry.raw_blocks,
            idempotency_key: Some(retry.idempotency_key),
        });
    }

    pub fn dispatch_prompt_for(
        &mut self,
        target: &PaneTarget,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
    ) {
        let target_sid = target.effective_session_id(self).map(str::to_string);
        target
            .session_mut(self)
            .thread
            .push_user_message(&content, files.clone());
        let summary = if content.len() > 60 {
            format!("{}…", content.chars().take(59).collect::<String>())
        } else {
            content.clone()
        };
        let conn = target.connection_mut(self);
        conn.record_outgoing("session/prompt", summary);
        conn.send(AgentRequest::Prompt {
            session_id: target_sid,
            content,
            files,
            skills,
        });
    }

    pub fn cancel_turn_for(&mut self, target: &PaneTarget) {
        let sid = target.effective_session_id(self).map(str::to_string);
        let conn = target.connection_mut(self);
        conn.record_outgoing("session/cancel", sid.as_deref().unwrap_or("active"));
        conn.send(AgentRequest::Cancel { session_id: sid });
    }

    pub fn steer_queued_message_for(&mut self, target: &PaneTarget, id: QueueEntryId) {
        let Some(entry) = target.session_mut(self).message_queue.remove(id) else {
            return;
        };
        self.dispatch_prompt_for(target, entry.content, entry.files, entry.skills);
    }

    pub fn remove_queued_message_for(&mut self, target: &PaneTarget, id: QueueEntryId) {
        target.session_mut(self).message_queue.remove(id);
    }

    pub fn set_config_option(&mut self, config_id: String, value: ConfigOptionValueUi) {
        let target = self.focused_pane_target();
        self.set_config_option_for(&target, config_id, value);
    }

    pub fn set_config_option_for(
        &mut self,
        target: &PaneTarget,
        config_id: String,
        value: ConfigOptionValueUi,
    ) {
        let sid = target.effective_session_id(self).map(str::to_string);
        let conn = target.connection_mut(self);
        conn.record_outgoing(
            "session/set_config_option",
            format!("{config_id}={value:?}"),
        );
        conn.send(AgentRequest::SetConfigOption {
            session_id: sid,
            config_id,
            value,
        });
    }

    // -------------------------------------------------------------------------
    // Permissions, Auth & Elicitation
    // -------------------------------------------------------------------------

    pub fn respond_permission_for(
        &mut self,
        target: &PaneTarget,
        request_id: u64,
        decision: PermissionDecision,
    ) {
        let conn = target.connection_mut(self);
        for s in conn
            .open_sessions
            .values_mut()
            .chain(std::iter::once(&mut conn.fallback_session))
        {
            s.thread.resolve_permission(request_id);
        }
        conn.record_outgoing("permission/respond", format!("#{request_id}"));
        conn.send(AgentRequest::RespondPermission {
            request_id,
            decision,
        });
    }

    pub fn authenticate_method_for(
        &mut self,
        target: &PaneTarget,
        method_id: String,
        method_name: String,
    ) {
        let conn = target.connection_mut(self);
        conn.record_outgoing("auth/login", &method_id);
        conn.send(AgentRequest::Authenticate {
            method_id,
            method_name,
        });
    }

    pub fn launch_terminal_auth_for(
        &mut self,
        target: &PaneTarget,
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    ) {
        let cwd = target.connection(self).cwd.clone();
        let env_pairs: Vec<(String, String)> = env.into_iter().collect();
        match spawn_terminal_auth(&command, &args, &env_pairs, &cwd) {
            Ok(()) => self.toast = Some(format!("Launched terminal auth: {command}")),
            Err(err) => target.connection_mut(self).last_error = Some(err.to_string()),
        }
    }

    pub fn submit_elicitation_for(&mut self, target: &PaneTarget, request_id: u64) {
        let pending = target
            .session(self)
            .thread
            .pending_elicitations()
            .iter()
            .find(|e| e.request_id == request_id)
            .cloned();
        let Some(pending) = pending else {
            return;
        };

        let mut values = BTreeMap::new();
        if let ElicitationModeUi::Form { fields, .. } = &pending.mode {
            let session = target.session(self);
            for field in fields {
                match elicitation_answer(session, field) {
                    Ok(Some(value)) => {
                        values.insert(field.name.clone(), value);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        target.session_mut(self).elicitation_error = Some(err);
                        return;
                    }
                }
            }
        }
        self.respond_elicitation_for(
            target,
            request_id,
            ElicitationDecision::Accept(values.into_iter().collect()),
        );
    }

    pub fn respond_elicitation_for(
        &mut self,
        target: &PaneTarget,
        request_id: u64,
        decision: ElicitationDecision,
    ) {
        let conn = target.connection_mut(self);
        for s in conn
            .open_sessions
            .values_mut()
            .chain(std::iter::once(&mut conn.fallback_session))
        {
            s.thread.resolve_elicitation(request_id);
            s.sync_elicitation_form();
        }
        conn.record_outgoing("elicitation/respond", format!("#{request_id}"));
        conn.send(AgentRequest::RespondElicitation {
            request_id,
            decision,
        });
    }
}

/// The answer entered for a form field, `None` for an optional field left empty, or a message
/// for the user if it is missing or outside the limits the agent has set.
fn elicitation_answer(
    session: &super::OpenSessionState,
    field: &ElicitationField,
) -> Result<Option<ElicitationValue>, String> {
    let invalid = |err: String| format!("`{}`: {err}", field.label);
    let missing = || {
        if field.required {
            Err(format!("`{}` is required.", field.label))
        } else {
            Ok(None)
        }
    };
    let choices = session.elicitation_choices.get(&field.name);
    match &field.kind {
        ElicitationFieldKind::Boolean { .. } => {
            let checked = session.elicitation_bools.get(&field.name).copied();
            Ok(Some(ElicitationValue::Boolean(checked.unwrap_or(false))))
        }
        ElicitationFieldKind::SingleSelect { .. } => match choices.and_then(|v| v.first()) {
            Some(choice) => Ok(Some(ElicitationValue::String(choice.clone()))),
            None => missing(),
        },
        ElicitationFieldKind::MultiSelect { min_items, .. } => {
            let selected = choices.cloned().unwrap_or_default();
            if selected.is_empty() && field.required {
                return Err(format!("Select at least one option for `{}`.", field.label));
            }
            if selected.is_empty() && min_items.is_some_and(|min| min > 0) {
                return Ok(None);
            }
            check_choice_count(&field.kind, selected.len()).map_err(invalid)?;
            Ok(Some(ElicitationValue::StringArray(selected)))
        }
        ElicitationFieldKind::Text { .. }
        | ElicitationFieldKind::Integer { .. }
        | ElicitationFieldKind::Number { .. } => {
            let raw = session
                .elicitation_texts
                .get(&field.name)
                .map_or("", |t| t.text.trim());
            if raw.is_empty() {
                return missing();
            }
            parse_freeform(&field.kind, raw).map(Some).map_err(invalid)
        }
    }
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{AgentEvent, PendingElicitation, TextFormat};

    use super::*;
    use crate::demo;

    fn field(name: &str, required: bool, kind: ElicitationFieldKind) -> ElicitationField {
        ElicitationField {
            name: name.into(),
            label: name.into(),
            description: None,
            required,
            kind,
        }
    }

    #[test]
    fn form_answers_stay_inside_the_limits_of_the_agent() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let (tx, sent) = async_channel::unbounded();
        s.connections[0].request_tx = tx;
        let pick = |required: bool| ElicitationFieldKind::MultiSelect {
            options: vec![],
            defaults: vec![],
            min_items: Some(2),
            max_items: required.then_some(2),
        };
        let mail = ElicitationFieldKind::Text {
            default: None,
            min_length: None,
            max_length: Some(20),
            format: Some(TextFormat::Email),
        };
        let count = ElicitationFieldKind::Integer {
            default: None,
            minimum: Some(1),
            maximum: Some(10),
        };
        let ratio = ElicitationFieldKind::Number {
            default: None,
            minimum: None,
            maximum: None,
        };
        let fields = vec![
            field("mail", true, mail),
            field("count", true, count.clone()),
            field("ratio", true, ratio),
            field("tags", true, pick(true)),
            field("no count", false, count),
            field("no tags", false, pick(false)),
        ];
        let request = PendingElicitation {
            request_id: 99,
            message: "Details".into(),
            mode: ElicitationModeUi::Form {
                title: None,
                description: None,
                fields,
            },
        };
        s.handle_agent_events_for(
            1,
            vec![AgentEvent::SessionEvent {
                session_id: "sess-arch".into(),
                event: Box::new(AgentEvent::ElicitationRequested(request)),
            }],
        );
        let pane = s.focused_pane_target();

        // Each wrong value is reported and keeps the form open until it is corrected.
        for (name, wrong, right) in [
            ("mail", "this is certainly not an address", "me@example.com"),
            ("mail", "no address", "me@example.com"),
            ("count", "4711", "10"),
            ("ratio", "nan", "0.5"),
        ] {
            for text in [wrong, right] {
                let texts = &mut pane.session_mut(&mut s).elicitation_texts;
                texts.insert(name.into(), TextEdit::new(text));
                s.submit_elicitation_for(&pane, 99);
                let error = pane.session(&s).elicitation_error.clone();
                let names_field = error.unwrap().contains(&format!("`{name}`"));
                assert_eq!(names_field, text == wrong, "{name}: {text}");
                assert!(sent.is_empty());
            }
        }
        for (count, ok) in [(1, false), (3, false), (2, true)] {
            let choices = &mut pane.session_mut(&mut s).elicitation_choices;
            choices.insert("tags".into(), vec!["x".into(); count]);
            s.submit_elicitation_for(&pane, 99);
            assert_eq!(!sent.is_empty(), ok, "{count} tags");
        }

        let Ok(AgentRequest::RespondElicitation { decision, .. }) = sent.try_recv() else {
            panic!("no answer sent");
        };
        let ElicitationDecision::Accept(values) = decision else {
            panic!("not accepted: {decision:?}");
        };
        let names: Vec<&str> = values.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["count", "mail", "ratio", "tags"]);
    }
}
