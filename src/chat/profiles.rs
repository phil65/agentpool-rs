//! Agent profile management, settings persistence, sheets, command palette, and keymap actions.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use gpui_kit::{
    App, ClickEvent, Context, Focusable as _, PathPromptOptions, SharedString, Window,
    component::{ActiveTheme as _, IndexPath, ThemeMode},
};

use agentpool_core::{
    persistence::write_json_pretty_atomic,
    services::agent::{
        AgentLaunchTarget, AgentProfile, AgentRequest, AgentSource, ConfigOptionKindUi,
        ConfigOptionUi, ConfigOptionValueUi, ConnectionStatus, RegistryAgent, SessionSetupOptions,
    },
    settings::{AppSettings, McpServerPreset, ThemePreference},
    thread::ExportFormat,
};

use super::{ChatAI, ConnectionId};
use crate::{
    actions::{
        CancelOrDismiss, CloseActiveSession, FindInTranscript, FocusComposer, ForkActiveSession,
        NewConnection, NewSession, NextConnection, OpenAgentsManager, OpenCommandPalette,
        OpenDebugLog, OpenSessionSetup, OpenSettings, SelectWorkspaceDirectory, ToggleChangesPanel,
        ToggleFilesPanel, ToggleSidebar, ToggleTheme, ToggleVoiceInput,
    },
    theme::{apply_font_scale, change_color_mode},
    ui::{
        agents::open_agents_manager_sheet,
        command_palette::{PaletteAction, PaletteSnapshot, open_command_palette},
        composer::{active_at_file_matches, active_slash_matches},
        session_setup::open_session_setup_sheet,
        settings::{SettingsSheetContext, open_settings_sheet},
        skills::open_skills_inspector_sheet,
    },
};

impl ChatAI {
    /// Persist `settings.json` atomically off the GPUI UI thread, serialized and
    /// skipping superseded snapshots so rapid toggles never block frames or race on disk.
    pub(crate) fn persist_settings(&self, cx: &App) {
        let my_gen = self.settings_save_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let latest_gen = self.settings_save_gen.clone();
        let lock = self.settings_save_lock.clone();
        let path = self.settings_store.path().to_path_buf();
        let data = self.settings_store.settings().clone();

        cx.background_executor()
            .spawn(async move {
                let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if latest_gen.load(Ordering::SeqCst) != my_gen {
                    return;
                }
                if let Err(err) = write_json_pretty_atomic(&path, &data) {
                    tracing::warn!("Failed to persist settings `{}`: {err}", path.display());
                }
            })
            .detach();
    }

    pub(crate) fn connect_agent(&mut self, cx: &mut Context<Self>) {
        let command = self.command_input.read(cx).value().trim().to_string();
        if command.is_empty() {
            self.active_connection_mut().last_error =
                Some("Enter an ACP v2 agent command to connect.".to_string());
            cx.notify();
            return;
        }
        let setup = self.session_setup.clone();
        let target = AgentLaunchTarget::from_quick_input(&command);
        let conn = self.active_connection_mut();
        conn.active_profile_id = None;
        conn.last_connect_target = Some(target.clone());
        conn.pending_reconnect_session_id = None;
        conn.last_error = None;
        conn.label = command.clone();
        let cwd = conn.cwd.clone();
        conn.record_outgoing("connect", command, cx);
        let _ = conn.send(AgentRequest::Connect { target, cwd, setup });
        cx.notify();
    }

    /// The session setup for a connection to `profile_id` (`None`: an ad-hoc command): the
    /// shared setup plus the profile's own switches.
    pub(crate) fn session_setup_for_profile(
        &self,
        profile_id: Option<&str>,
    ) -> SessionSetupOptions {
        let mut setup = self.session_setup.clone();
        let profile = profile_id.and_then(|id| self.agent_profiles.find(id));
        setup.local_tools = profile.is_some_and(|p| p.local_tools);
        setup.local_tools_trust_agent = profile.is_some_and(|p| p.local_tools_trust_agent);
        setup
    }

    pub(crate) fn reconnect_agent(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.active_connection().last_connect_target.clone() else {
            return;
        };
        let setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        let conn = self.active_connection_mut();
        conn.last_error = None;
        let cwd = conn.cwd.clone();
        conn.record_outgoing("reconnect", target.display_label(), cx);
        let _ = conn.send(AgentRequest::Connect { target, cwd, setup });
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
        let setup = self.session_setup_for_profile(Some(&profile.id));
        match profile.to_launch_target() {
            Ok(target) => {
                self.selected_profile_id = Some(profile.id.clone());
                let conn = self.active_connection_mut();
                conn.active_profile_id = Some(profile.id);
                conn.last_connect_target = Some(target.clone());
                conn.pending_reconnect_session_id = None;
                conn.label = profile.name;
                conn.last_error = None;
                let cwd = conn.cwd.clone();
                conn.record_outgoing("connect", target.display_label(), cx);
                let _ = conn.send(AgentRequest::Connect { target, cwd, setup });
            }
            Err(err) => {
                self.active_connection_mut().last_error = Some(err.to_string());
            }
        }
        cx.notify();
    }

    pub(super) fn apply_profile_default_config_options_for(
        &mut self,
        connection_id: ConnectionId,
        session_id: &str,
        options: &[ConfigOptionUi],
        cx: &mut Context<Self>,
    ) {
        let Some(profile_id) = self
            .connection_by_id(connection_id)
            .and_then(|c| c.active_profile_id.clone())
        else {
            return;
        };
        let Some(profile) = self.agent_profiles.find(&profile_id) else {
            return;
        };
        if profile.default_config_options.is_empty() {
            return;
        }
        let defaults = profile.default_config_options.clone();
        let Some(conn) = self.connection_by_id(connection_id) else {
            return;
        };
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
                    conn.record_outgoing(
                        "session/set_config_option",
                        format!("{}={target_val} (profile default)", opt.id),
                        cx,
                    );
                    let _ = conn.send(AgentRequest::SetConfigOption {
                        session_id: Some(session_id.to_string()),
                        config_id: opt.id.clone(),
                        value: ConfigOptionValueUi::Id(target_val.clone()),
                    });
                }
                (
                    ConfigOptionKindUi::Boolean { current_value },
                    serde_json::Value::Bool(target_val),
                ) if target_val != current_value => {
                    conn.record_outgoing(
                        "session/set_config_option",
                        format!("{}={target_val} (profile default)", opt.id),
                        cx,
                    );
                    let _ = conn.send(AgentRequest::SetConfigOption {
                        session_id: Some(session_id.to_string()),
                        config_id: opt.id.clone(),
                        value: ConfigOptionValueUi::Boolean(*target_val),
                    });
                }
                _ => {}
            }
        }
    }

    pub(crate) fn save_active_config_as_profile_defaults(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.active_connection().active_profile_id.clone() else {
            return;
        };
        let Some(mut profile) = self.agent_profiles.find(&profile_id).cloned() else {
            return;
        };
        let config_options = self
            .active_thread_entity()
            .read(cx)
            .config_options()
            .to_vec();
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
            self.active_connection_mut().last_error =
                Some(format!("Failed to save profile defaults: {err}"));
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
            BTreeMap::new(),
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
                self.selected_profile_id =
                    self.agent_profiles.default_profile().map(|p| p.id.clone());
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
        let initial_commands: Vec<String> = self
            .agent_profiles
            .profiles()
            .iter()
            .filter_map(|p| match &p.source {
                AgentSource::Custom { command, .. } => {
                    let s = command.to_string_lossy().into_owned();
                    (!s.is_empty()).then_some(s)
                }
                AgentSource::Registry { .. } | AgentSource::Remote { .. } => None,
            })
            .collect();
        open_agents_manager_sheet(chat, config_path, initial_commands, window, cx);
    }

    pub(crate) fn open_session_setup_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = cx.entity().clone();
        let initial = self.session_setup.clone();
        let initial_presets = self.settings_store.settings().mcp_server_presets.clone();
        let allow_delegation = self
            .settings_store
            .settings()
            .workspace_mcp_allow_delegation;
        open_session_setup_sheet(chat, initial, initial_presets, allow_delegation, window, cx);
    }

    pub(crate) fn open_skills_inspector_sheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_workspace_files_scanned(cx);
        let chat = cx.entity().clone();
        open_skills_inspector_sheet(chat, window, cx);
    }

    pub(crate) fn open_settings_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = cx.entity().clone();
        let chat_for_defaults = chat.clone();
        let conn = self.active_connection();
        let connected_agent_name = match &conn.status {
            ConnectionStatus::Connected { agent_name, .. } => Some(agent_name.clone()),
            _ => None,
        };
        let can_save_agent_defaults = conn.is_connected()
            && conn.active_profile_id.is_some()
            && !self
                .active_thread_entity()
                .read(cx)
                .config_options()
                .is_empty();
        let ctx = SettingsSheetContext {
            settings: self.settings_store.settings().clone(),
            settings_path: self.settings_store.path().display().to_string(),
            connected_agent_name,
            can_save_agent_defaults,
        };

        let on_save = Rc::new(
            move |new_settings: AppSettings, window: &mut Window, cx: &mut gpui_kit::App| {
                chat.update(cx, |this, cx| {
                    this.apply_settings(new_settings, window, cx);
                });
            },
        );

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
        self.narrow_auto_collapsed = false;
        self.sync_sidebar_dock_open(self.sidebar_open, window, cx);
        let show_archived_changed = self.active_connection().session_list.show_archived()
            != new_settings.show_archived_sessions;
        for conn in &mut self.connections {
            conn.session_list
                .set_show_archived(new_settings.show_archived_sessions);
        }
        match new_settings.theme {
            ThemePreference::Light => change_color_mode(ThemeMode::Light, window, cx),
            ThemePreference::Dark => change_color_mode(ThemeMode::Dark, window, cx),
            ThemePreference::System => {}
        }
        apply_font_scale(new_settings.font_scale, cx);
        self.session_setup.additional_directories =
            new_settings.default_additional_directories.clone();
        self.session_setup.system_prompt = new_settings.default_system_prompt.clone();
        self.session_setup.mcp_servers = new_settings.enabled_mcp_servers();

        let speech_changed = self.settings_store.settings().speech != new_settings.speech;
        let workspace_mcp_changed = self.settings_store.settings().workspace_mcp_enabled
            != new_settings.workspace_mcp_enabled
            || self
                .settings_store
                .settings()
                .workspace_mcp_allow_delegation
                != new_settings.workspace_mcp_allow_delegation;
        *self.settings_store.settings_mut() = new_settings;
        if speech_changed {
            self.rebuild_speech_state(window, cx);
        }
        if workspace_mcp_changed {
            self.sync_workspace_mcp_runtime();
        }
        self.sync_workspace_mcp_snapshot();
        self.persist_settings(cx);
        if show_archived_changed && self.active_connection().is_connected() {
            self.refresh_sessions(cx);
        }
        cx.notify();
    }

    pub(crate) fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = cx.entity().clone();
        let conn = self.active_connection();
        let active_session = conn.active_session();
        let thread = active_session.thread.read(cx);
        let has_transcript_entries = !active_session.viewed_thread(thread).entries().is_empty();
        let snapshot = PaletteSnapshot {
            is_connected: conn.is_connected(),
            can_fork: conn.capabilities.can_fork_session,
            can_close_session: conn.open_sessions.len() > 1 && conn.active_session_id.is_some(),
            can_llm_providers: conn.capabilities.can_llm_providers,
            has_transcript_entries,
            is_dark_mode: cx.theme().mode.is_dark(),
            sidebar_open: self.sidebar_open,
            is_voice_active: self.speech_state.read(cx).status().is_active(),
            connections: self
                .connections
                .iter()
                .map(|c| {
                    let detail = if c.id == self.active_connection_id {
                        format!("{} (active)", c.cwd_basename())
                    } else {
                        c.cwd_basename()
                    };
                    (c.id, c.display_name(), detail)
                })
                .collect(),
            profiles: self
                .agent_profiles
                .profiles()
                .iter()
                .map(|p| (p.id.clone(), p.name.clone(), p.display_command()))
                .collect(),
            sessions: conn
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
            PaletteAction::NewConnection => {
                self.new_connection(window, cx);
            }
            PaletteAction::NextConnection => self.cycle_connection(cx),
            PaletteAction::CloseActiveSession => self.close_active_session(cx),
            PaletteAction::FocusComposer => self.focus_composer(window, cx),
            PaletteAction::Quit => cx.quit(),
            PaletteAction::SwitchConnection(id) => {
                self.switch_connection(id, cx);
            }
            PaletteAction::ConnectProfile(id) => self.connect_profile_by_id(&id, cx),
            PaletteAction::ResumeSession(sid) => {
                if let Some(summary) = self
                    .active_connection()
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
                let cwd = self.active_connection().cwd.clone();
                self.new_session_in_dir(cwd, cx);
            }
            PaletteAction::ForkSession => {
                if let Some(sid) = self
                    .active_connection()
                    .active_session_id()
                    .map(str::to_string)
                {
                    self.fork_session(sid, cx);
                }
            }
            PaletteAction::FindInTranscript => {
                self.open_transcript_search(window, cx);
            }
            PaletteAction::ExportTranscriptMarkdown => {
                self.export_active_transcript(ExportFormat::Markdown, cx);
            }
            PaletteAction::ExportTranscriptJson => {
                self.export_active_transcript(ExportFormat::Json, cx);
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
                self.narrow_auto_collapsed = false;
                self.sync_sidebar_dock_open(self.sidebar_open, window, cx);
                self.settings_store.settings_mut().sidebar_open = self.sidebar_open;
                self.persist_settings(cx);
                cx.notify();
            }
            PaletteAction::ToggleFilesPanel => {
                self.toggle_files_panel(window, cx);
            }
            PaletteAction::ToggleChangesPanel => {
                self.toggle_changes_panel(window, cx);
            }
            PaletteAction::SplitActiveSession => {
                let conn_id = self.active_connection_id;
                if let Some(sid) = self
                    .active_connection()
                    .active_session_id()
                    .map(str::to_string)
                {
                    let sub = self.active_session().viewed_subagent_id.clone();
                    self.open_session_in_split(conn_id, sid, sub, window, cx);
                }
            }
            PaletteAction::OpenAgentsManager => self.open_agents_manager_sheet(window, cx),
            PaletteAction::OpenProviders => self.open_providers_sheet(window, cx),
            PaletteAction::OpenSessionSetup => self.open_session_setup_sheet(window, cx),
            PaletteAction::OpenSkillsInspector => self.open_skills_inspector_sheet(window, cx),
            PaletteAction::OpenSettings => self.open_settings_sheet(window, cx),
            PaletteAction::OpenDebugLog => self.open_debug_log_sheet(window, cx),
            PaletteAction::ToggleVoiceInput => self.toggle_voice_input(window, cx),
            PaletteAction::SelectCwd => self.prompt_select_cwd(cx),
        }
    }

    pub(crate) fn set_session_setup(
        &mut self,
        setup: SessionSetupOptions,
        mcp_presets: Vec<McpServerPreset>,
        workspace_mcp_enabled: bool,
        workspace_mcp_allow_delegation: bool,
        start_new_session: bool,
        cx: &mut Context<Self>,
    ) {
        {
            let settings = self.settings_store.settings_mut();
            settings.default_additional_directories = setup.additional_directories.clone();
            settings.default_system_prompt = setup.system_prompt.clone();
            settings.mcp_server_presets = mcp_presets;
            settings.workspace_mcp_enabled = workspace_mcp_enabled;
            settings.workspace_mcp_allow_delegation =
                workspace_mcp_enabled && workspace_mcp_allow_delegation;
        }
        self.persist_settings(cx);

        self.session_setup = setup;
        self.sync_workspace_mcp_runtime();
        self.sync_workspace_mcp_snapshot();
        if start_new_session && self.active_connection().is_connected() {
            let cwd = self.active_connection().cwd.clone();
            self.record_outgoing("session/new", "updated setup", cx);
            let setup = self.session_setup.clone();
            let _ = self.active_connection().send(AgentRequest::NewSession {
                cwd: Some(cwd),
                setup,
                delegation_id: None,
            });
        }
        cx.notify();
    }

    pub(super) fn on_action_open_command_palette(
        &mut self,
        _: &OpenCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_command_palette(window, cx);
    }

    pub(super) fn on_action_new_connection(
        &mut self,
        _: &NewConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_connection(window, cx);
    }

    pub(super) fn on_action_next_connection(
        &mut self,
        _: &NextConnection,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_connection(cx);
    }

    pub(super) fn on_action_new_session(
        &mut self,
        _: &NewSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_palette_action(PaletteAction::NewSession, window, cx);
    }

    pub(super) fn on_action_close_active_session(
        &mut self,
        _: &CloseActiveSession,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_active_session(cx);
    }

    /// Close the active session unless it is the connection's last open one.
    fn close_active_session(&mut self, cx: &mut Context<Self>) {
        let conn = self.active_connection();
        if conn.open_sessions.len() > 1
            && let Some(sid) = conn.active_session_id.clone()
        {
            self.close_session(sid, cx);
        }
    }

    pub(super) fn on_action_fork_active_session(
        &mut self,
        _: &ForkActiveSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_connection().capabilities.can_fork_session {
            self.handle_palette_action(PaletteAction::ForkSession, window, cx);
        }
    }

    pub(super) fn on_action_find_in_transcript(
        &mut self,
        _: &FindInTranscript,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_transcript_search(window, cx);
    }

    pub(super) fn on_action_toggle_sidebar(
        &mut self,
        _: &ToggleSidebar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_palette_action(PaletteAction::ToggleSidebar, window, cx);
    }

    pub(super) fn on_action_toggle_files_panel(
        &mut self,
        _: &ToggleFilesPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_files_panel(window, cx);
    }

    pub(super) fn on_action_toggle_changes_panel(
        &mut self,
        _: &ToggleChangesPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_changes_panel(window, cx);
    }

    pub(super) fn on_action_open_settings(
        &mut self,
        _: &OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings_sheet(window, cx);
    }

    pub(super) fn on_action_open_agents_manager(
        &mut self,
        _: &OpenAgentsManager,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_agents_manager_sheet(window, cx);
    }

    pub(super) fn on_action_open_session_setup(
        &mut self,
        _: &OpenSessionSetup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_session_setup_sheet(window, cx);
    }

    pub(super) fn on_action_open_debug_log(
        &mut self,
        _: &OpenDebugLog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_debug_log_sheet(window, cx);
    }

    pub(super) fn on_action_toggle_theme(
        &mut self,
        _: &ToggleTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_palette_action(PaletteAction::ToggleThemeMode, window, cx);
    }

    pub(super) fn on_action_select_workspace_dir(
        &mut self,
        _: &SelectWorkspaceDirectory,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt_select_cwd(cx);
    }

    pub(super) fn on_action_focus_composer(
        &mut self,
        _: &FocusComposer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_composer(window, cx);
    }

    /// Focus the active session's composer, leaving a subagent view first.
    fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_session().viewed_subagent_id.is_some() {
            self.inspect_subagent(None, cx);
        }
        let handle = self.active_session().text_input.focus_handle(cx);
        handle.focus(window, cx);
    }

    pub(super) fn on_action_toggle_voice_input(
        &mut self,
        _: &ToggleVoiceInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_voice_input(window, cx);
    }

    pub(super) fn on_action_cancel_or_dismiss(
        &mut self,
        _: &CancelOrDismiss,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.speech_state.read(cx).status().is_active() {
            self.cancel_voice_input(cx);
        } else if self.renaming_session_id.is_some() {
            self.cancel_rename_session(cx);
        } else if self.active_session().search_open {
            self.close_transcript_search(window, cx);
        } else if !active_slash_matches(self, cx).is_empty() {
            self.active_session_mut().slash_autocomplete_dismissed = true;
            cx.notify();
        } else if active_at_file_matches(self, cx).is_some() {
            self.active_session_mut().at_autocomplete_dismissed = true;
            cx.notify();
        } else if self.active_connection().is_connected()
            && self.active_thread_entity().read(cx).is_running()
        {
            self.cancel_turn(cx);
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
                        let conn = chat.active_connection_mut();
                        conn.cwd = dir.clone();
                        conn.workspace_files.clear();
                        conn.local_skills.clear();
                        conn.workspace_files_cwd = None;
                        chat.settings_store.settings_mut().last_cwd = Some(dir);
                        chat.persist_settings(cx);
                        chat.ensure_workspace_files_scanned(cx);
                        if chat.active_connection().is_connected() {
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
        let conn = self.active_connection();
        if conn.is_connected() || conn.is_connecting() || conn.is_auth_required() {
            self.record_outgoing("disconnect", "user requested", cx);
            let _ = self.active_connection().send(AgentRequest::Disconnect);
        } else {
            self.connect_agent(cx);
        }
    }

    pub(crate) fn on_logout_click(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_connection().can_logout() {
            self.record_outgoing("auth/logout", "", cx);
            let _ = self.active_connection().send(AgentRequest::Logout);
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
        let _ = self.active_connection().send(AgentRequest::RetrySession);
        cx.notify();
    }
}
