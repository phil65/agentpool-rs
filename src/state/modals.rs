//! Modal form state and inspector/registry/settings/provider actions on [`AppState`].

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentpool_core::{
    delegation::ConnectionId,
    services::agent::{
        AgentProfile, AgentRequest, AgentSource, LlmProtocolUi, McpServerConfig, RegistryAgent,
        format_args_line, format_env_lines, format_header_lines, parse_args_line, parse_env_lines,
        parse_header_lines,
    },
    settings::{AppSettings, McpServerPreset, SessionGrouping},
    thread::{
        ExportFormat, export_thread_json, export_thread_markdown, normalize_dir_key,
        suggested_export_filename,
    },
};
use mcp_registry::{
    ConfigField, ResolveValues, ResolvedServer, ServerDetail, collect_option_fields,
    preferred_option, resolve_server,
};
use rune::{Image, TextEdit};
use schema_form::Form;

use super::{ActiveModal, AppState, HooksState, LightboxImage, SharedServerState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentsTab {
    Saved,
    Registry,
    SharedServer,
    Hooks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentFormMode {
    Local,
    Remote,
    /// Editing a profile added from the ACP Registry: its name and env vars only.
    Registry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupTab {
    Configured,
    Registry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAddMode {
    Stdio,
    Http,
    Acp,
}

pub struct AgentsModalState {
    pub tab: AgentsTab,
    pub form_mode: AgentFormMode,
    pub editing_id: Option<String>,
    pub name: TextEdit,
    pub icon_path: TextEdit,
    pub command: TextEdit,
    pub args: TextEdit,
    pub env: TextEdit,
    pub url: TextEdit,
    pub bearer_token: TextEdit,
    pub headers: TextEdit,
    pub local_tools: bool,
    pub local_tools_trust_agent: bool,
    pub form_error: Option<String>,
    pub registry_search: TextEdit,
    pub registry_loading: bool,
    pub registry_error: Option<String>,
    pub shared_server: SharedServerState,
    pub hooks: HooksState,
}

impl Default for AgentsModalState {
    fn default() -> Self {
        Self {
            tab: AgentsTab::Saved,
            form_mode: AgentFormMode::Local,
            editing_id: None,
            name: TextEdit::new(""),
            icon_path: TextEdit::new(""),
            command: TextEdit::new(""),
            args: TextEdit::new(""),
            env: TextEdit::new(""),
            url: TextEdit::new(""),
            bearer_token: TextEdit::new(""),
            headers: TextEdit::new(""),
            local_tools: false,
            local_tools_trust_agent: false,
            form_error: None,
            registry_search: TextEdit::new(""),
            registry_loading: false,
            registry_error: None,
            shared_server: SharedServerState::default(),
            hooks: HooksState::default(),
        }
    }
}

pub struct SetupModalState {
    pub tab: SetupTab,
    pub system_prompt: TextEdit,
    pub system_prompt_override: bool,
    pub mcp_mode: McpAddMode,
    pub mcp_name: TextEdit,
    pub mcp_command_or_url: TextEdit,
    pub mcp_args: TextEdit,
    pub mcp_error: Option<String>,
    pub registry_search: TextEdit,
    pub registry_loading: bool,
    pub registry_error: Option<String>,
    pub registry_gen: u64,
    /// The registry server being configured before it is added (its required env vars,
    /// headers and arguments).
    pub registry_draft: Option<RegistryConfigDraft>,
    /// Whether each launcher a registry package needs (`npx`, `uvx`, `docker`, …) is on PATH.
    pub runtime_available: HashMap<String, bool>,
}

/// A registry server being configured in the MCP Registry tab.
pub struct RegistryConfigDraft {
    pub server: ServerDetail,
    pub fields: Vec<(ConfigField, TextEdit)>,
    /// Run a stdio server through the ACP connection (`mcp/message`) instead of by the agent.
    pub use_acp_tunnel: bool,
    pub error: Option<String>,
}

/// Launchers registry packages use, probed once when the registry tab opens.
const MCP_RUNTIMES: &[&str] = &["npx", "uvx", "docker", "dnx"];

/// The preset that was added from this MCP Registry server. A preset saved without its registry
/// name is recognised by its short name and what it starts.
pub fn find_registry_preset<'a>(
    presets: &'a [McpServerPreset],
    server: &ServerDetail,
) -> Option<&'a McpServerPreset> {
    let starts_server = |preset: &McpServerPreset| match &preset.server {
        McpServerConfig::Stdio { args, .. } | McpServerConfig::Acp { args, .. } => {
            server.packages.iter().any(|pkg| {
                args.iter().any(|arg| {
                    arg.strip_prefix(pkg.identifier.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['@', '=', ':']))
                })
            })
        }
        // The part before the first variable, which has been filled in.
        McpServerConfig::Http { url, .. } => server
            .remotes
            .iter()
            .any(|r| url.starts_with(r.url.split('{').next().unwrap_or_default())),
    };
    presets
        .iter()
        .find(|p| p.registry_name.as_deref() == Some(server.name.as_str()))
        .or_else(|| {
            presets.iter().find(|p| {
                p.registry_name.is_none()
                    && p.name() == short_registry_name(server)
                    && starts_server(p)
            })
        })
}

/// The short part of a server's reverse-DNS name (`io.github.user/weather` → `weather`).
fn short_registry_name(server: &ServerDetail) -> &str {
    server
        .name
        .rsplit_once('/')
        .map(|(_, tail)| tail)
        .filter(|s| !s.is_empty())
        .unwrap_or(&server.name)
}

/// Preset name for a server added from the MCP Registry: that of its preset if it has one,
/// else its short name, with the vendor in front if another preset has that name
/// (`com.acme/mcp` → `acme-mcp`).
fn registry_preset_name(presets: &[McpServerPreset], server: &ServerDetail) -> String {
    if let Some(preset) = find_registry_preset(presets, server) {
        return preset.name().to_string();
    }
    let short = short_registry_name(server);
    let vendor = server
        .name
        .rsplit_once('/')
        .and_then(|(namespace, _)| namespace.rsplit('.').next())
        .filter(|v| !v.is_empty())
        .unwrap_or("registry");
    let long = format!("{vendor}-{short}");
    let numbered = (2..).map(|n| format!("{long}-{n}"));
    [short.to_string(), long.clone()]
        .into_iter()
        .chain(numbered)
        .find(|name| presets.iter().all(|p| p.name() != name))
        .expect("there is always a free number")
}

/// Turn a resolved registry server into a preset config (stdio optionally tunnelled over ACP).
pub fn resolved_server_to_mcp_config(
    name: String,
    resolved: ResolvedServer,
    use_acp_tunnel: bool,
) -> McpServerConfig {
    match resolved {
        ResolvedServer::Stdio { command, args, env } if use_acp_tunnel => McpServerConfig::Acp {
            name,
            command: PathBuf::from(command),
            args,
            env,
        },
        ResolvedServer::Stdio { command, args, env } => McpServerConfig::Stdio {
            name,
            command: PathBuf::from(command),
            args,
            env,
        },
        ResolvedServer::Http { url, headers, .. } => McpServerConfig::Http { name, url, headers },
    }
}

impl Default for SetupModalState {
    fn default() -> Self {
        Self {
            tab: SetupTab::Configured,
            system_prompt: TextEdit::new(""),
            system_prompt_override: false,
            mcp_mode: McpAddMode::Stdio,
            mcp_name: TextEdit::new(""),
            mcp_command_or_url: TextEdit::new(""),
            mcp_args: TextEdit::new(""),
            mcp_error: None,
            registry_search: TextEdit::new(""),
            registry_loading: false,
            registry_error: None,
            registry_gen: 0,
            registry_draft: None,
            runtime_available: HashMap::new(),
        }
    }
}

/// The dialog with the form of a JSON Schema. So far only the demo scenes open it.
pub struct FormModalState {
    pub title: String,
    pub form: Form<TextEdit>,
}

pub struct ProvidersModalState {
    pub editing_id: Option<String>,
    pub protocol: LlmProtocolUi,
    pub base_url: TextEdit,
    pub headers: TextEdit,
    pub error: Option<String>,
}

impl Default for ProvidersModalState {
    fn default() -> Self {
        Self {
            editing_id: None,
            protocol: LlmProtocolUi::OpenAi,
            base_url: TextEdit::new(""),
            headers: TextEdit::new(""),
            error: None,
        }
    }
}

pub struct SettingsFormState {
    pub default_system_prompt: TextEdit,
    pub default_system_prompt_override: bool,
    pub speech_endpoint: TextEdit,
    pub speech_model: TextEdit,
    pub speech_api_key: TextEdit,
    pub speech_language: TextEdit,
}

impl SettingsFormState {
    pub fn from_settings(s: &AppSettings) -> Self {
        Self {
            default_system_prompt: TextEdit::new(
                s.default_system_prompt.clone().unwrap_or_default(),
            ),
            default_system_prompt_override: s.default_system_prompt_mode.is_override(),
            speech_endpoint: TextEdit::new(s.speech.endpoint_url.clone()),
            speech_model: TextEdit::new(s.speech.model.clone()),
            speech_api_key: TextEdit::new(if s.speech.api_key_in_keyring {
                agentpool_core::secrets::MASK.to_string()
            } else {
                s.speech.api_key.clone().unwrap_or_default()
            }),
            speech_language: TextEdit::new(s.speech.language.clone().unwrap_or_default()),
        }
    }
}

impl AppState {
    // -------------------------------------------------------------------------
    // Inspector, Files, Git, Export & Modals
    // -------------------------------------------------------------------------

    pub fn scan_active_workspace(&mut self) {
        let id = self.active_connection_id;
        let cwd = self.active_connection().active_session_cwd();
        let Some(rt) = &self.runtime else {
            return;
        };
        rt.scan_workspace(id, cwd.clone());
        let conn = self.active_connection_mut();
        if *conn.scanned_cwd() != cwd {
            conn.set_workspace_files(Vec::new());
            conn.local_skills.clear();
        }
        conn.workspace_files_cwd = Some(cwd);
    }

    /// The files, skills and Git changes of the session in use, if it is in another folder than the
    /// one before.
    pub(super) fn follow_session_folder(&mut self) {
        let conn = self.active_connection();
        if self.runtime.is_none() || *conn.scanned_cwd() == conn.active_session_cwd() {
            return;
        }
        self.scan_active_workspace();
        self.git_changes = None;
        if self.inspector_pane.is_open() && self.inspector_tab == super::InspectorTab::GitChanges {
            self.refresh_git_changes();
        }
    }

    pub fn refresh_git_changes(&mut self) {
        let cwd = self.active_connection().active_session_cwd();
        if let Some(rt) = &self.runtime {
            rt.load_git_changes(cwd);
        }
    }

    pub fn open_lightbox(&mut self, image: Image) {
        self.image_zoom.reset();
        self.lightbox = Some(LightboxImage { image });
    }

    pub fn save_image_to_path(&mut self, path: PathBuf, bytes: Arc<[u8]>) {
        match agentpool_core::persistence::write_atomic(&path, &bytes) {
            Ok(()) => self.toast = Some(format!("Saved image to {}", path.display())),
            Err(err) => self.toast = Some(format!("Failed to save image: {err}")),
        }
    }

    pub fn open_file_in_viewer(&mut self, path: PathBuf) {
        self.open_file_in_tab(path, true);
    }

    pub fn export_active_transcript(&mut self, format: ExportFormat) {
        let conn = self.active_connection();
        let thread = conn.active_session().viewed_thread();
        let content = match format {
            ExportFormat::Markdown => export_thread_markdown(thread),
            ExportFormat::Json => match export_thread_json(thread) {
                Ok(json) => json,
                Err(err) => {
                    self.active_connection_mut().last_error = Some(err.to_string());
                    return;
                }
            },
        };
        let filename = suggested_export_filename(thread, format);
        let dest = conn.cwd.join(filename);
        if let Some(rt) = &self.runtime {
            rt.write_export(dest, content);
        } else {
            self.toast = Some(format!("Prepared export ({} bytes)", content.len()));
        }
    }

    pub fn open_settings_modal(&mut self) {
        self.settings_form = SettingsFormState::from_settings(self.settings_store.settings());
        self.active_modal = Some(ActiveModal::Settings);
    }

    /// Closes the dialog if its form is valid, and tells the value.
    pub fn submit_form_modal(&mut self) {
        let value = self.form_modal.as_mut().and_then(|m| m.form.submit());
        if let Some(value) = value {
            self.toast = Some(value.to_string());
            self.form_modal = None;
            self.active_modal = None;
        }
    }

    pub fn open_provider_editor(&mut self, provider_id: &str) {
        let Some(prov) = self
            .active_connection()
            .providers
            .iter()
            .find(|p| p.provider_id == provider_id)
            .cloned()
        else {
            return;
        };
        let protocol = prov
            .current
            .as_ref()
            .map(|c| c.api_type.clone())
            .or_else(|| prov.supported.first().cloned())
            .unwrap_or(LlmProtocolUi::OpenAi);
        let base_url = prov
            .current
            .as_ref()
            .map(|c| c.base_url.clone())
            .unwrap_or_default();
        self.providers_modal = ProvidersModalState {
            editing_id: Some(prov.provider_id),
            protocol,
            base_url: TextEdit::new(base_url),
            headers: TextEdit::new(""),
            error: None,
        };
    }

    pub fn save_provider_form(&mut self) {
        let Some(provider_id) = self.providers_modal.editing_id.clone() else {
            return;
        };
        let base_url = self.providers_modal.base_url.text.trim().to_string();
        if base_url.is_empty() {
            self.providers_modal.error = Some("Base URL is required.".into());
            return;
        }
        let headers = match parse_header_lines(&self.providers_modal.headers.text) {
            Ok(h) => h,
            Err(err) => {
                self.providers_modal.error = Some(err);
                return;
            }
        };
        let api_type = self.providers_modal.protocol.clone();
        let conn = self.active_connection_mut();
        conn.record_outgoing(
            "providers/set",
            format!("{provider_id} ({}, {base_url})", api_type.wire_id()),
        );
        conn.send(AgentRequest::SetProvider {
            provider_id: provider_id.clone(),
            api_type,
            base_url,
            headers,
        });
        self.providers_modal.editing_id = None;
        self.providers_modal.error = None;
        self.toast = Some(format!("Updated provider `{provider_id}`"));
    }

    pub fn disable_provider(&mut self, provider_id: String) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("providers/disable", &provider_id);
        conn.send(AgentRequest::DisableProvider {
            provider_id: provider_id.clone(),
        });
        if self.providers_modal.editing_id.as_deref() == Some(provider_id.as_str()) {
            self.providers_modal.editing_id = None;
        }
        self.toast = Some(format!("Disabled provider `{provider_id}`"));
    }

    pub fn refresh_providers(&mut self) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("providers/list", "refresh");
        conn.send(AgentRequest::ListProviders);
    }

    pub fn save_settings_form(&mut self) {
        let s = self.settings_store.settings_mut();
        let sp = self
            .settings_form
            .default_system_prompt
            .text
            .trim()
            .to_string();
        s.default_system_prompt = (!sp.is_empty()).then_some(sp);
        s.default_system_prompt_mode = if self.settings_form.default_system_prompt_override {
            agentpool_core::services::agent::SystemPromptModeUi::Override
        } else {
            agentpool_core::services::agent::SystemPromptModeUi::Append
        };
        self.session_setup.system_prompt_mode = s.default_system_prompt_mode;
        s.speech.endpoint_url = self.settings_form.speech_endpoint.text.trim().to_string();
        s.speech.model = self.settings_form.speech_model.text.trim().to_string();
        let key_writes = s.set_speech_api_key(&self.settings_form.speech_api_key.text);
        let lang = self.settings_form.speech_language.text.trim().to_string();
        s.speech.language = (!lang.is_empty()).then_some(lang);
        self.persist_settings();
        self.submit_secret_writes(key_writes);
        self.toast = Some("Settings saved".into());
        self.active_modal = None;
    }

    pub fn open_agents_modal(&mut self) {
        self.active_modal = Some(ActiveModal::AgentsManager);
        if self.registry_cache.is_none() && !self.agents_modal.registry_loading {
            self.fetch_acp_registry(false);
        }
        self.watch_shared_server();
        self.watch_hooks();
    }

    pub fn fetch_acp_registry(&mut self, force_refresh: bool) {
        if let Some(rt) = &self.runtime {
            self.agents_modal.registry_loading = true;
            self.agents_modal.registry_error = None;
            rt.fetch_acp_registry(force_refresh);
        }
    }

    /// Load a saved profile into the form to edit it; saving replaces it under the same id.
    /// Values in the keyring show masked and stay as they are unless changed.
    pub fn open_agent_profile_editor(&mut self, id: &str) {
        let Some(profile) = self.agent_profiles.find(id).cloned() else {
            return;
        };
        let m = &mut self.agents_modal;
        m.tab = AgentsTab::Saved;
        m.editing_id = Some(profile.id.clone());
        m.name = TextEdit::new(profile.name.clone());
        m.icon_path = TextEdit::new(
            profile
                .icon_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        m.command = TextEdit::new("");
        m.args = TextEdit::new("");
        m.env = TextEdit::new("");
        m.url = TextEdit::new("");
        m.bearer_token = TextEdit::new("");
        m.headers = TextEdit::new("");
        m.local_tools = profile.local_tools;
        m.local_tools_trust_agent = profile.local_tools_trust_agent;
        m.form_error = None;
        let secrets = format_env_lines(&profile.masked_secret_map());
        match &profile.source {
            AgentSource::Custom { command, args, .. } => {
                m.form_mode = AgentFormMode::Local;
                m.command = TextEdit::new(command.display().to_string());
                m.args = TextEdit::new(format_args_line(args));
                m.env = TextEdit::new(secrets);
            }
            AgentSource::Registry { .. } => {
                m.form_mode = AgentFormMode::Registry;
                m.env = TextEdit::new(secrets);
            }
            AgentSource::Remote { url, .. } => {
                m.form_mode = AgentFormMode::Remote;
                m.url = TextEdit::new(url.clone());
                m.bearer_token = TextEdit::new(profile.masked_bearer_token());
                m.headers = TextEdit::new(format_header_lines(&profile.masked_secret_map()));
            }
        }
    }

    /// Leave the profile editor without saving; the form is empty again for a new profile.
    pub fn cancel_agent_profile_edit(&mut self) {
        self.reset_agent_profile_form();
    }

    fn reset_agent_profile_form(&mut self) {
        let m = &mut self.agents_modal;
        if m.form_mode == AgentFormMode::Registry {
            m.form_mode = AgentFormMode::Local;
        }
        m.editing_id = None;
        m.name = TextEdit::new("");
        m.icon_path = TextEdit::new("");
        m.command = TextEdit::new("");
        m.args = TextEdit::new("");
        m.env = TextEdit::new("");
        m.url = TextEdit::new("");
        m.bearer_token = TextEdit::new("");
        m.headers = TextEdit::new("");
        m.local_tools = false;
        m.local_tools_trust_agent = false;
        m.form_error = None;
    }

    pub fn save_agent_profile_form(&mut self) {
        let name = self.agents_modal.name.text.trim().to_string();
        if name.is_empty() {
            self.agents_modal.form_error = Some("Profile name is required.".into());
            return;
        }
        let editing = self.agents_modal.editing_id.is_some();
        self.refresh_agent_profiles();
        if editing && self.agents_modal.editing_id.is_none() {
            self.toast = Some("This agent profile was deleted in the meantime".into());
            return;
        }
        let old = self
            .agents_modal
            .editing_id
            .as_deref()
            .and_then(|id| self.agent_profiles.find(id))
            .cloned();
        let source = match self.agents_modal.form_mode {
            AgentFormMode::Local => {
                let cmd = self.agents_modal.command.text.trim().to_string();
                if cmd.is_empty() {
                    self.agents_modal.form_error = Some("Command is required.".into());
                    return;
                }
                let args = parse_args_line(&self.agents_modal.args.text);
                let env = match parse_env_lines(&self.agents_modal.env.text) {
                    Ok(map) => map,
                    Err(err) => {
                        self.agents_modal.form_error = Some(err);
                        return;
                    }
                };
                AgentSource::Custom {
                    command: PathBuf::from(cmd),
                    args,
                    env,
                }
            }
            AgentFormMode::Remote => {
                let url = self.agents_modal.url.text.trim().to_string();
                if url.is_empty() {
                    self.agents_modal.form_error = Some("Remote URL is required.".into());
                    return;
                }
                let bearer = self.agents_modal.bearer_token.text.trim().to_string();
                let headers = match parse_header_lines(&self.agents_modal.headers.text) {
                    Ok(map) => map,
                    Err(err) => {
                        self.agents_modal.form_error = Some(err);
                        return;
                    }
                };
                AgentSource::Remote {
                    url,
                    bearer_token: (!bearer.is_empty()).then_some(bearer),
                    headers,
                }
            }
            AgentFormMode::Registry => {
                let Some(AgentSource::Registry {
                    registry_id,
                    auto_approve,
                    ..
                }) = old.as_ref().map(|p| &p.source)
                else {
                    self.agents_modal.form_error =
                        Some("Registry profiles are added from the ACP Registry tab.".into());
                    return;
                };
                let env = match parse_env_lines(&self.agents_modal.env.text) {
                    Ok(map) => map,
                    Err(err) => {
                        self.agents_modal.form_error = Some(err);
                        return;
                    }
                };
                AgentSource::Registry {
                    registry_id: registry_id.clone(),
                    env,
                    auto_approve: *auto_approve,
                }
            }
        };

        let id = self
            .agents_modal
            .editing_id
            .clone()
            .unwrap_or_else(|| self.agent_profiles.unique_id_for_name(&name));
        let was_empty = self.agent_profiles.profiles().is_empty();
        let mut profile = AgentProfile {
            id: id.clone(),
            name,
            icon_path: (!self.agents_modal.icon_path.text.trim().is_empty())
                .then(|| PathBuf::from(self.agents_modal.icon_path.text.trim())),
            source,
            default_config_options: old
                .as_ref()
                .map(|p| p.default_config_options.clone())
                .unwrap_or_default(),
            // The form does not show it: what the file has stays.
            meta: old.as_ref().and_then(|p| p.meta.clone()),
            local_tools: self.agents_modal.local_tools,
            local_tools_trust_agent: self.agents_modal.local_tools_trust_agent,
            disabled: old.as_ref().is_some_and(|p| p.disabled),
            permissions: old.as_ref().map(|p| p.permissions).unwrap_or_default(),
            secret_keys: Vec::new(),
            bearer_token_in_keyring: false,
        };
        // Values the edit form left masked stay in the keyring.
        let kept = match &old {
            Some(old) => profile.keep_masked_secrets(old),
            None => Ok(()),
        };
        if let Err(err) = kept {
            self.agents_modal.form_error = Some(err);
            return;
        }
        // The bearer token and secret-looking env vars / headers go to the keyring.
        let writes = self.agent_profiles.upsert_secured(profile, &[]);
        self.agent_picker_icons.remove(&id);
        self.refresh_agent_picker_icons();
        if was_empty {
            self.agent_profiles.set_default(Some(id));
        }
        let _ = self.agent_profiles.save();
        let awaiting_secrets = !writes.is_empty();
        self.submit_secret_writes(writes);
        if self.runtime.is_some() && !awaiting_secrets {
            self.ensure_saved_agent_connections();
        }
        if old.is_some() {
            self.toast = Some("Agent profile updated".into());
        }
        self.reset_agent_profile_form();
        self.sync_workspace_mcp_snapshot();
    }

    pub fn add_registry_agent_profile(&mut self, agent: &RegistryAgent) {
        self.refresh_agent_profiles();
        let id = self.agent_profiles.unique_id_for_name(&agent.name);
        let profile = AgentProfile::registry(id.clone(), &agent.name, &agent.id, BTreeMap::new());
        self.agent_profiles.upsert(profile);
        self.refresh_agent_picker_icons();
        let _ = self.agent_profiles.save();
        self.selected_profile_id = Some(id);
        self.toast = Some(format!("Added `{}` to saved profiles", agent.name));
        if self.runtime.is_some() {
            self.ensure_saved_agent_connections();
        }
        self.sync_workspace_mcp_snapshot();
    }

    pub fn open_setup_modal(&mut self) {
        self.setup_modal.system_prompt =
            TextEdit::new(self.session_setup.system_prompt.clone().unwrap_or_default());
        self.setup_modal.system_prompt_override =
            self.session_setup.system_prompt_mode.is_override();
        self.active_modal = Some(ActiveModal::SessionSetup);
    }

    pub fn fetch_mcp_registry(&mut self, append: bool) {
        let Some(rt) = self.runtime.clone() else {
            return;
        };
        self.setup_modal.registry_gen = self.setup_modal.registry_gen.wrapping_add(1);
        let generation = self.setup_modal.registry_gen;
        let query = self.setup_modal.registry_search.text.trim().to_string();
        let cursor = if append {
            self.mcp_registry_next_cursor.clone()
        } else {
            None
        };
        self.setup_modal.registry_loading = true;
        self.setup_modal.registry_error = None;
        rt.fetch_mcp_registry(generation, query, cursor, append);
    }

    /// Open the MCP Registry tab: fetch the first page and probe launchers once.
    pub fn open_mcp_registry_tab(&mut self) {
        self.setup_modal.tab = SetupTab::Registry;
        if self.mcp_registry_cache.is_empty() && !self.setup_modal.registry_loading {
            self.fetch_mcp_registry(false);
        }
        if self.setup_modal.runtime_available.is_empty() {
            self.setup_modal.runtime_available = MCP_RUNTIMES
                .iter()
                .map(|bin| {
                    (
                        bin.to_string(),
                        agentpool_core::services::agent::is_command_available(Path::new(bin)),
                    )
                })
                .collect();
        }
    }

    /// Whether the connected agent can host stdio MCP servers tunnelled over ACP.
    pub fn can_mcp_over_acp(&self) -> bool {
        self.active_connection().capabilities.can_mcp_acp
    }

    /// Add a registry server as a preset, or open its configuration form first when it needs
    /// values (env vars, headers, arguments) without defaults.
    pub fn begin_add_registry_server(&mut self, server: ServerDetail) {
        let Some(option) = preferred_option(&server) else {
            self.setup_modal.registry_error = Some(format!(
                "`{}` has no supported package or remote transport.",
                server.name
            ));
            return;
        };
        let fields = collect_option_fields(option);
        let is_stdio = matches!(option, mcp_registry::ServerOption::Package(_));
        let use_acp_tunnel = is_stdio && self.can_mcp_over_acp();
        let needs_input = fields.iter().any(|f| f.is_required && f.default.is_none());
        if !needs_input && let Ok(resolved) = resolve_server(&server, &ResolveValues::new()) {
            self.upsert_registry_preset(&server, resolved, use_acp_tunnel, &[]);
            self.setup_modal.registry_draft = None;
            return;
        }
        let fields = fields
            .into_iter()
            .map(|field| {
                let value = field.default.clone().unwrap_or_default();
                (field, TextEdit::new(value))
            })
            .collect();
        self.setup_modal.registry_error = None;
        self.setup_modal.registry_draft = Some(RegistryConfigDraft {
            server,
            fields,
            use_acp_tunnel,
            error: None,
        });
    }

    /// Resolve the configured draft and add it as a preset (or show what is missing).
    pub fn confirm_registry_draft(&mut self) {
        let Some(draft) = self.setup_modal.registry_draft.as_mut() else {
            return;
        };
        let mut values = ResolveValues::new();
        let mut secret_values = Vec::new();
        for (field, edit) in &draft.fields {
            let value = edit.text.trim();
            if !value.is_empty() {
                values.values.insert(field.key.clone(), value.to_string());
                if field.is_secret {
                    secret_values.push(value.to_string());
                }
            }
        }
        match resolve_server(&draft.server, &values) {
            Ok(resolved) => {
                let draft = self
                    .setup_modal
                    .registry_draft
                    .take()
                    .expect("draft present");
                self.upsert_registry_preset(
                    &draft.server,
                    resolved,
                    draft.use_acp_tunnel,
                    &secret_values,
                );
            }
            Err(err) => draft.error = Some(err.to_string()),
        }
    }

    /// Add (or replace) the preset; values of `secret_values` (inputs the registry marks
    /// secret) and secret-looking env vars / headers go to the system keyring.
    fn upsert_registry_preset(
        &mut self,
        server: &ServerDetail,
        resolved: ResolvedServer,
        use_acp_tunnel: bool,
        secret_values: &[String],
    ) {
        let settings = self.settings_store.settings_mut();
        let name = registry_preset_name(&settings.mcp_server_presets, server);
        let config = resolved_server_to_mcp_config(name.clone(), resolved, use_acp_tunnel);
        let secret_values: Vec<&str> = secret_values.iter().map(String::as_str).collect();
        let writes = settings.upsert_mcp_preset(config, &secret_values);
        if let Some(preset) = settings
            .mcp_server_presets
            .iter_mut()
            .find(|p| p.name() == name)
        {
            preset.registry_name = Some(server.name.clone());
        }
        self.refresh_mcp_setup();
        self.persist_settings();
        self.setup_modal.registry_error = None;
        self.toast = Some(format!("Added MCP server `{name}`"));
        self.submit_secret_writes(writes);
    }

    pub fn add_mcp_preset_from_form(&mut self) {
        let name = self.setup_modal.mcp_name.text.trim().to_string();
        let target = self.setup_modal.mcp_command_or_url.text.trim().to_string();
        if name.is_empty() || target.is_empty() {
            self.setup_modal.mcp_error = Some("Name and command/URL are required.".into());
            return;
        }
        let config = match self.setup_modal.mcp_mode {
            McpAddMode::Stdio => McpServerConfig::Stdio {
                name,
                command: PathBuf::from(target),
                args: parse_args_line(&self.setup_modal.mcp_args.text),
                env: BTreeMap::new(),
            },
            McpAddMode::Http => McpServerConfig::Http {
                name,
                url: target,
                headers: BTreeMap::new(),
            },
            McpAddMode::Acp => McpServerConfig::Acp {
                name,
                command: PathBuf::from(target),
                args: parse_args_line(&self.setup_modal.mcp_args.text),
                env: BTreeMap::new(),
            },
        };
        let writes = self
            .settings_store
            .settings_mut()
            .upsert_mcp_preset(config, &[]);
        self.refresh_mcp_setup();
        self.persist_settings();
        self.submit_secret_writes(writes);
        self.setup_modal.mcp_name = TextEdit::new("");
        self.setup_modal.mcp_command_or_url = TextEdit::new("");
        self.setup_modal.mcp_args = TextEdit::new("");
        self.setup_modal.mcp_error = None;
    }

    pub fn toggle_dir_collapsed(&mut self, connection_id: ConnectionId, dir: &Path) {
        let key = normalize_dir_key(dir);
        let Some(conn) = self.connection_mut(connection_id) else {
            return;
        };
        let set = &mut conn.collapsed_dirs;
        if !set.remove(&key) {
            set.insert(key);
        }
    }

    pub fn toggle_session_grouping(&mut self) {
        let next = match self.settings_store.settings().session_grouping {
            SessionGrouping::Flat => SessionGrouping::ByDirectory,
            SessionGrouping::ByDirectory => SessionGrouping::Flat,
        };
        self.settings_store.settings_mut().session_grouping = next;
        self.persist_settings();
    }
}
