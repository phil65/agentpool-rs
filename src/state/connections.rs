//! Connection, agent profile, and agent picker orchestration on [`AppState`].

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use agentpool_core::{
    delegation::ConnectionId,
    services::agent::{
        AgentLaunchTarget, AgentRequest, AgentSource, ConfigOptionValueUi, ConnectionStatus,
        SessionSetupOptions,
    },
};
use async_channel::unbounded;
use rune::TextEdit;

use super::{ActiveModal, AppState, ConnectionState, OpenSessionState};

impl AppState {
    // -------------------------------------------------------------------------
    // Connections & profiles
    // -------------------------------------------------------------------------

    pub fn active_connection(&self) -> &ConnectionState {
        self.connections
            .iter()
            .find(|c| c.id == self.active_connection_id)
            .unwrap_or(&self.connections[0])
    }

    pub fn active_connection_mut(&mut self) -> &mut ConnectionState {
        let active_id = self.active_connection_id;
        let idx = self
            .connections
            .iter()
            .position(|c| c.id == active_id)
            .unwrap_or(0);
        &mut self.connections[idx]
    }

    pub fn connection_mut(&mut self, id: ConnectionId) -> Option<&mut ConnectionState> {
        self.connections.iter_mut().find(|c| c.id == id)
    }

    pub fn active_session(&self) -> &OpenSessionState {
        self.active_connection().active_session()
    }

    pub fn active_session_mut(&mut self) -> &mut OpenSessionState {
        self.active_connection_mut().active_session_mut()
    }

    /// The folder the user works in: the one of the active connection, unless another agent has
    /// started that connection and named its folder.
    pub(super) fn own_cwd(&self) -> &Path {
        let active = self.active_connection();
        if !active.delegated {
            return &active.cwd;
        }
        let own = self.connections.iter().find(|c| !c.delegated);
        own.map_or(&self.closed_own_cwd, |own| &own.cwd)
    }

    /// The folder to connect `conn_id` in, or to open a session in. Another agent may have named that
    /// of a delegated connection when no Local tools were offered there. With them, it is only used if
    /// `ask_agent` could name it now, else the user's own folder takes its place.
    pub(super) fn cwd_for_setup(
        &mut self,
        conn_id: ConnectionId,
        setup: &SessionSetupOptions,
    ) -> PathBuf {
        let own_cwd = self.own_cwd().to_path_buf();
        let Some(conn) = self.connections.iter().find(|c| c.id == conn_id) else {
            return own_cwd;
        };
        if setup.local_tools
            && conn.delegated
            && self.check_delegated_cwd(Some(&conn.cwd), &own_cwd).is_err()
        {
            if let Some(conn) = self.connection_mut(conn_id) {
                conn.cwd = own_cwd.clone();
            }
            return own_cwd;
        }
        conn.cwd.clone()
    }

    pub fn add_connection(&mut self) -> ConnectionId {
        let id = self.next_connection_id;
        self.next_connection_id += 1;
        let cwd = self.own_cwd().to_path_buf();
        let req_tx = if let Some(rt) = &self.runtime {
            rt.spawn_connection(id, Some(self.workspace_mcp_server.clone()))
        } else {
            unbounded().0
        };
        let label = format!("Agent {id}");
        let mut conn = ConnectionState::new(id, label, cwd.clone(), req_tx);
        conn.session_list
            .set_show_archived(self.settings_store.settings().show_archived_sessions);
        conn.session_list
            .set_filter_cwd(self.settings_store.settings().filter_sessions_by_cwd);
        self.connections.push(conn);
        self.active_connection_id = id;
        self.sync_focused_pane_from_active();
        if let Some(rt) = &self.runtime {
            rt.scan_workspace(id, cwd);
        }
        self.sync_workspace_mcp_snapshot();
        id
    }

    /// Keep one long-running ACP connection per saved agent. Initialization and quota/status
    /// work without creating a session; selecting the agent later reuses this connection.
    pub fn ensure_saved_agent_connections(&mut self) {
        let mut ids: Vec<_> = self
            .agent_profiles
            .profiles()
            .iter()
            .map(|profile| profile.id.clone())
            .collect();
        // Reuse the initial empty connection for the remembered UI selection.
        ids.sort_by_key(|id| (self.selected_profile_id.as_deref() != Some(id.as_str())) as u8);
        for id in ids {
            if self
                .connections
                .iter()
                .any(|conn| conn.active_profile_id.as_deref() == Some(id.as_str()))
            {
                continue;
            }
            let Some(profile) = self.agent_profiles.find(&id).cloned() else {
                continue;
            };
            let Ok(target) = profile.to_launch_target() else {
                continue;
            };
            let mut setup = self.connect_setup_for_profile(Some(&id));
            setup.defer_initial_session = true;

            let reuse_initial = self.connections.len() == 1
                && self.active_connection().active_profile_id.is_none()
                && matches!(
                    self.active_connection().status,
                    ConnectionStatus::Disconnected
                )
                && self.selected_profile_id.as_deref() == Some(id.as_str());
            let conn_id = if reuse_initial {
                self.active_connection_id
            } else {
                let id = self.next_connection_id;
                self.next_connection_id += 1;
                let cwd = self.own_cwd().to_path_buf();
                let request_tx = if let Some(rt) = &self.runtime {
                    rt.spawn_connection(id, Some(self.workspace_mcp_server.clone()))
                } else {
                    unbounded().0
                };
                let mut conn =
                    ConnectionState::new(id, profile.name.clone(), cwd.clone(), request_tx);
                conn.session_list
                    .set_show_archived(self.settings_store.settings().show_archived_sessions);
                conn.session_list
                    .set_filter_cwd(self.settings_store.settings().filter_sessions_by_cwd);
                if let Some(rt) = &self.runtime {
                    rt.scan_workspace(id, cwd);
                }
                self.connections.push(conn);
                id
            };
            let Some(conn) = self.connection_mut(conn_id) else {
                continue;
            };
            conn.reset_for_new_backend(&profile.name);
            conn.active_profile_id = Some(profile.id.clone());
            conn.last_connect_target = Some(target.clone());
            conn.label = profile.name.clone();
            let cwd = conn.cwd.clone();
            conn.record_outgoing("connect", profile.name);
            conn.send(AgentRequest::Connect { target, cwd, setup });
        }
    }

    pub fn switch_connection(&mut self, id: ConnectionId) {
        if self.connections.iter().any(|c| c.id == id) {
            self.active_connection_id = id;
            if let Some(profile_id) = self.active_connection().active_profile_id.clone() {
                self.selected_profile_id = Some(profile_id);
            }
            self.active_connection_mut().active_session_mut().has_unread = false;
            self.sync_focused_pane_from_active();
            self.sync_workspace_mcp_snapshot();
        }
    }

    pub fn open_agent_picker(&mut self) {
        self.agent_picker_query = TextEdit::new("");
        self.active_modal = Some(ActiveModal::AgentPicker);
        self.refresh_agent_picker_icons();
        if self.registry_cache.is_none() && !self.agents_modal.registry_loading {
            self.fetch_acp_registry(false);
        }
        self.query_picker_options();
    }

    fn query_picker_options(&self) {
        let conn = self.active_connection();
        if conn.is_connected() && conn.capabilities.can_session_options {
            conn.send(AgentRequest::QuerySessionOptions {
                cwd: conn.cwd.clone(),
                additional_directories: self.session_setup.additional_directories.clone(),
                session_id: None,
            });
        }
    }

    pub(super) fn refresh_agent_picker_icons(&mut self) {
        for profile in self.agent_profiles.profiles() {
            if self.agent_picker_icons.contains_key(&profile.id) {
                continue;
            }
            let registry_id = match &profile.source {
                AgentSource::Registry { registry_id, .. } => Some(registry_id.as_str()),
                _ => {
                    let name = profile.name.to_ascii_lowercase();
                    if name.contains("codex") {
                        Some("codex-acp")
                    } else if name.contains("claude") {
                        Some("claude-acp")
                    } else if name.contains("antigravity") {
                        Some("antigravity-acp")
                    } else {
                        None
                    }
                }
            };
            let path = profile
                .icon_path
                .as_ref()
                .or_else(|| registry_id.and_then(|id| self.registry_icons.get(id)));
            if let Some(path) = path
                && std::fs::metadata(path)
                    .is_ok_and(|meta| meta.is_file() && meta.len() <= 2_000_000)
                && let Ok(bytes) = std::fs::read(path)
            {
                self.agent_picker_icons.insert(
                    profile.id.clone(),
                    self.image_cache.load(Arc::<[u8]>::from(bytes)),
                );
            }
        }
    }

    /// Select a saved agent without replacing another live backend.
    pub fn select_picker_profile(&mut self, profile_id: &str) {
        if let Some(id) = self
            .connections
            .iter()
            .find(|c| {
                c.active_profile_id.as_deref() == Some(profile_id)
                    && (c.is_connected() || c.is_connecting() || c.is_auth_required())
            })
            .map(|c| c.id)
        {
            self.switch_connection(id);
            self.query_picker_options();
            return;
        }
        if self.active_connection().is_connected()
            || self.active_connection().is_connecting()
            || self.active_connection().is_auth_required()
        {
            self.add_connection();
        }
        self.connect_profile_by_id(profile_id);
    }

    pub fn choose_picker_model(&mut self, config_id: String, value: String) {
        let current_has_option = self
            .active_connection()
            .active_session()
            .thread
            .config_options()
            .iter()
            .any(|option| option.id == config_id);
        if current_has_option {
            self.set_config_option(config_id.clone(), ConfigOptionValueUi::Id(value.clone()));
        }
        self.active_connection_mut()
            .model_defaults
            .insert(config_id.clone(), serde_json::Value::String(value.clone()));
        if let Some(profile_id) = self.active_connection().active_profile_id.clone()
            && let Some(mut profile) = self.agent_profiles.find(&profile_id).cloned()
        {
            profile
                .default_config_options
                .insert(config_id, serde_json::Value::String(value));
            self.agent_profiles.upsert(profile);
            let _ = self.agent_profiles.save();
        }
        if !current_has_option {
            self.create_new_session();
        }
        self.active_modal = None;
    }

    pub fn close_connection(&mut self, id: ConnectionId) {
        if self.connections.len() <= 1 {
            return;
        }
        if let Some(pos) = self.connections.iter().position(|c| c.id == id) {
            self.connections[pos].send(AgentRequest::Disconnect);
            let closed = self.connections.remove(pos);
            if !closed.delegated {
                self.closed_own_cwd = closed.cwd;
            }
            if self.active_connection_id == id {
                self.active_connection_id = self.connections[0].id;
            }
            if self.sidebar_connection_filter_id == Some(id) {
                self.sidebar_connection_filter_id = None;
            }
            self.on_connection_closed_in_workspace(id);
            self.sync_workspace_mcp_snapshot();
        }
    }

    pub fn session_setup_for_profile(&self, profile_id: Option<&str>) -> SessionSetupOptions {
        let mut setup = self.session_setup.clone();
        let profile = profile_id.and_then(|id| self.agent_profiles.find(id));
        setup.local_tools = profile.is_some_and(|p| p.local_tools);
        setup.local_tools_trust_agent = profile.is_some_and(|p| p.local_tools_trust_agent);
        if let Some(profile) = profile {
            setup.initial_config_options = profile
                .default_config_options
                .iter()
                .map(|(id, value)| (id.clone(), value.clone()))
                .collect();
        }
        setup
    }

    pub fn connect_quick_command(&mut self, command: &str) {
        let command = command.trim();
        if command.is_empty() {
            self.active_connection_mut().last_error =
                Some("Enter an ACP v2 agent command or ws:// / https:// URL.".to_string());
            return;
        }
        let setup = self.session_setup_for_profile(None);
        let target = AgentLaunchTarget::from_quick_input(command);
        let conn = self.active_connection_mut();
        conn.reset_for_new_backend(command);
        conn.active_profile_id = None;
        conn.last_connect_target = Some(target.clone());
        conn.pending_reconnect_session_id = None;
        conn.last_error = None;
        conn.stderr_tail.clear();
        conn.label = command.to_string();
        let cwd = conn.cwd.clone();
        conn.record_outgoing("connect", command);
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }

    pub fn connect_profile_by_id(&mut self, id: &str) {
        if let Some(conn_id) = self
            .connections
            .iter()
            .find(|conn| conn.active_profile_id.as_deref() == Some(id))
            .map(|conn| conn.id)
        {
            self.switch_connection(conn_id);
            if self.active_connection().is_connected()
                && self.active_connection().open_sessions.is_empty()
            {
                self.create_new_session();
            } else if matches!(
                self.active_connection().status,
                ConnectionStatus::Disconnected
            ) {
                self.reconnect_active();
            }
            return;
        }
        let Some(profile) = self.agent_profiles.find(id).cloned() else {
            return;
        };
        let mut setup = self.connect_setup_for_profile(Some(&profile.id));
        setup.defer_initial_session = self.active_modal == Some(ActiveModal::AgentPicker);
        match profile.to_launch_target() {
            Ok(target) => {
                let cwd = self.cwd_for_setup(self.active_connection_id, &setup);
                let conn = self.active_connection_mut();
                conn.reset_for_new_backend(&profile.name);
                conn.active_profile_id = Some(profile.id.clone());
                conn.last_connect_target = Some(target.clone());
                conn.pending_reconnect_session_id = None;
                conn.last_error = None;
                conn.stderr_tail.clear();
                conn.label = profile.name.clone();
                conn.record_outgoing("connect", profile.name.clone());
                conn.send(AgentRequest::Connect { target, cwd, setup });
                self.selected_profile_id = Some(profile.id);
            }
            Err(err) => {
                self.active_connection_mut().last_error = Some(err.to_string());
            }
        }
    }

    /// Stop one saved agent process without changing the selected agent.
    pub fn stop_agent_profile(&mut self, profile_id: &str) {
        let Some(id) = self
            .connections
            .iter()
            .find(|conn| conn.active_profile_id.as_deref() == Some(profile_id) && !conn.delegated)
            .map(|conn| conn.id)
        else {
            return;
        };
        self.stop_connection(id);
    }

    /// Stop a connection's ACP process, retaining its tab and saved profile.
    pub fn stop_connection(&mut self, id: ConnectionId) {
        let Some(conn) = self.connection_mut(id) else {
            return;
        };
        if matches!(conn.status, ConnectionStatus::Disconnected) {
            return;
        }
        conn.pending_reconnect_session_id = conn.active_session_id.clone();
        conn.record_outgoing("disconnect", conn.display_name());
        conn.send(AgentRequest::Disconnect);
    }

    /// Restart a stopped temporary connection without opening a session or changing selection.
    pub fn start_connection(&mut self, id: ConnectionId) {
        let Some(conn) = self.connections.iter().find(|conn| conn.id == id) else {
            return;
        };
        if conn.is_connected() || conn.is_connecting() {
            return;
        }
        let Some(target) = conn.last_connect_target.clone() else {
            return;
        };
        let profile_id = conn.active_profile_id.clone();
        let mut setup = self.connect_setup_for_profile(profile_id.as_deref());
        setup.defer_initial_session = true;
        let cwd = self.cwd_for_setup(id, &setup);
        let Some(conn) = self.connection_mut(id) else {
            return;
        };
        conn.reset_for_new_backend(&target.display_label());
        conn.active_profile_id = profile_id;
        conn.last_connect_target = Some(target.clone());
        conn.pending_reconnect_session_id = None;
        conn.last_error = None;
        conn.record_outgoing("connect", target.display_label());
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }

    /// Start a saved agent's ACP connection for quota/status, without opening a session.
    pub fn start_agent_profile(&mut self, profile_id: &str) {
        let Some(profile) = self.agent_profiles.find(profile_id).cloned() else {
            return;
        };
        let Some(conn_id) = self
            .connections
            .iter()
            .find(|conn| conn.active_profile_id.as_deref() == Some(profile_id) && !conn.delegated)
            .map(|conn| conn.id)
        else {
            self.ensure_saved_agent_connections();
            return;
        };
        if self
            .connections
            .iter()
            .any(|conn| conn.id == conn_id && (conn.is_connected() || conn.is_connecting()))
        {
            return;
        }
        let Ok(target) = profile.to_launch_target() else {
            return;
        };
        let mut setup = self.connect_setup_for_profile(Some(profile_id));
        setup.defer_initial_session = true;
        let Some(conn) = self.connection_mut(conn_id) else {
            return;
        };
        conn.reset_for_new_backend(&profile.name);
        conn.active_profile_id = Some(profile.id);
        conn.last_connect_target = Some(target.clone());
        conn.pending_reconnect_session_id = None;
        conn.last_error = None;
        let cwd = conn.cwd.clone();
        conn.record_outgoing("connect", profile.name);
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }

    pub fn reconnect_active(&mut self) {
        self.reconnect_connection(self.active_connection_id);
    }

    pub fn reconnect_connection(&mut self, conn_id: ConnectionId) {
        let Some(conn_ref) = self.connections.iter().find(|c| c.id == conn_id) else {
            return;
        };
        let Some(target) = conn_ref.last_connect_target.clone() else {
            return;
        };
        let profile_id = conn_ref.active_profile_id.clone();
        let setup = self.connect_setup_for_profile(profile_id.as_deref());
        let cwd = self.cwd_for_setup(conn_id, &setup);
        let Some(conn) = self.connection_mut(conn_id) else {
            return;
        };
        conn.last_error = None;
        conn.stderr_tail.clear();
        conn.record_outgoing("reconnect", target.display_label());
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }
}
