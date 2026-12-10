//! Persistent, GPUI-free application settings (`settings.json`).
//!
//! Stored alongside `agents.json` in the platform-standard `chatai` config directory.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::secrets::{self, SecretStore, SecureOutcome};
use crate::services::agent::McpServerConfig;

/// A persisted client-side MCP server preset stored in `settings.json`.
///
/// Keeping an `enabled` toggle lets users enable/disable saved MCP servers per
/// session without re-entering commands, arguments, or URLs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerPreset {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub server: McpServerConfig,
    /// Env vars (stdio / ACP) or headers (HTTP) whose values live in the system keyring and
    /// are left out of `server` (see [`crate::secrets`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_keys: Vec<String>,
}

impl McpServerPreset {
    pub fn enabled(server: McpServerConfig) -> Self {
        Self {
            enabled: true,
            server,
            secret_keys: Vec::new(),
        }
    }

    pub fn name(&self) -> &str {
        self.server.name()
    }
}

/// Preferred color theme mode for the desktop UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    /// Human-readable display label.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// Preferred UI text scale (`Theme::font_size`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontScale {
    Compact,
    #[default]
    Default,
    Large,
}

impl FontScale {
    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Default => "Default",
            Self::Large => "Large",
        }
    }

    pub fn font_size_px(self) -> f32 {
        match self {
            Self::Compact => 13.0,
            Self::Default => 14.0,
            Self::Large => 16.0,
        }
    }
}

/// How the Sessions sidebar groups sessions below the Pinned section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionGrouping {
    /// Group sessions into collapsible folders keyed by their primary ACP v2 `cwd`.
    #[default]
    ByDirectory,
    /// Show a flat recency-ordered session list.
    Flat,
}

/// Speech input backend used by the composer microphone button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechBackend {
    /// Native OS speech recognition (macOS `SFSpeechRecognizer`, Windows Speech Recognition).
    #[default]
    System,
    /// OpenAI-compatible `/v1/audio/transcriptions` HTTP endpoint
    /// (works with OpenAI, Groq Whisper, or local `whisper-server` / `speaches`).
    OpenAiCompatible,
    /// Record a 16 kHz mono WAV clip and attach it directly to the prompt
    /// (sent as native ACP v2 `ContentBlock::Audio` when supported by the agent).
    AudioClip,
}

impl SpeechBackend {
    /// Human-readable label for the Settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::OpenAiCompatible => "Whisper API",
            Self::AudioClip => "Audio Clip",
        }
    }

    /// Whether the current platform ships a built-in OS speech recognizer.
    pub fn system_supported() -> bool {
        cfg!(any(target_os = "macos", target_os = "windows"))
    }
}

/// Default OpenAI-compatible transcription endpoint URL.
pub const DEFAULT_STT_ENDPOINT: &str = "https://api.openai.com/v1/audio/transcriptions";
/// Default OpenAI-compatible transcription model.
pub const DEFAULT_STT_MODEL: &str = "whisper-1";
/// Local `whisper.cpp` (`whisper-server`) / `speaches` preset endpoint URL.
pub const LOCAL_WHISPER_ENDPOINT: &str = "http://127.0.0.1:8080/v1/audio/transcriptions";
/// Groq Whisper preset endpoint URL.
pub const GROQ_STT_ENDPOINT: &str = "https://api.groq.com/openai/v1/audio/transcriptions";
/// Groq Whisper preset model.
pub const GROQ_STT_MODEL: &str = "whisper-large-v3-turbo";

fn default_stt_endpoint() -> String {
    DEFAULT_STT_ENDPOINT.to_string()
}

fn default_stt_model() -> String {
    DEFAULT_STT_MODEL.to_string()
}

/// Persistent voice input preferences stored inside `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechSettings {
    #[serde(default)]
    pub backend: SpeechBackend,
    #[serde(default = "default_stt_endpoint")]
    pub endpoint_url: String,
    #[serde(default = "default_stt_model")]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Optional ISO-639-1 / BCP-47 language hint (e.g. `"en"`, `"de"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl Default for SpeechSettings {
    fn default() -> Self {
        Self {
            backend: SpeechBackend::System,
            endpoint_url: default_stt_endpoint(),
            model: default_stt_model(),
            api_key: None,
            language: None,
        }
    }
}

impl SpeechSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

fn default_true() -> bool {
    true
}

/// Persistent user preferences serialized to `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default)]
    pub font_scale: FontScale,
    #[serde(default)]
    pub session_grouping: SessionGrouping,
    #[serde(default = "default_true")]
    pub sidebar_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_dock_width: Option<u32>,
    #[serde(default)]
    pub bottom_dock_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom_dock_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_dock_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_additional_directories: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_server_presets: Vec<McpServerPreset>,
    /// Opt-in toggle to expose the built-in `agentpool-workspace` MCP server to connected agents.
    #[serde(default)]
    pub workspace_mcp_enabled: bool,
    /// Separate opt-in toggle allowing agents to delegate tasks to other configured agents
    /// (`ask_agent` / `cancel_agent_task`) via the built-in workspace MCP server.
    #[serde(default)]
    pub workspace_mcp_allow_delegation: bool,
    /// Legacy unscoped pinned session IDs (preserved for backward-compatible deserialization).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_session_ids: Vec<String>,
    /// Agent-scoped pinned session IDs (`agent_scope_key -> ordered session IDs`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pinned_sessions: BTreeMap<String, Vec<String>>,
    /// Persisted collapsed working-directory folder groups in the Sessions sidebar.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collapsed_dir_groups: Vec<PathBuf>,
    #[serde(default)]
    pub show_archived_sessions: bool,
    #[serde(default)]
    pub filter_sessions_by_cwd: bool,
    #[serde(default = "default_true")]
    pub auto_connect_default_agent: bool,
    #[serde(default = "default_true")]
    pub desktop_notifications: bool,
    #[serde(default, skip_serializing_if = "SpeechSettings::is_default")]
    pub speech: SpeechSettings,
}

impl AppSettings {
    /// Return only the currently enabled MCP servers for passing to ACP `session/*` requests,
    /// with their secrets read back from the keyring.
    pub fn enabled_mcp_servers(&self) -> Vec<McpServerConfig> {
        self.enabled_mcp_servers_with(&*secrets::store())
    }

    pub fn enabled_mcp_servers_with(&self, store: &dyn SecretStore) -> Vec<McpServerConfig> {
        self.mcp_server_presets
            .iter()
            .filter(|preset| preset.enabled)
            .map(|preset| secrets::resolve_preset(preset, store))
            .collect()
    }

    /// Add a preset, replacing one with the same name (and its keyring entries). Env vars /
    /// headers whose names look secret, or whose values contain one of `known_secret_values`
    /// (registry inputs marked secret), go to the keyring.
    pub fn upsert_mcp_preset(
        &mut self,
        server: McpServerConfig,
        known_secret_values: &[&str],
    ) -> SecureOutcome {
        self.upsert_mcp_preset_with(server, known_secret_values, &*secrets::store())
    }

    pub fn upsert_mcp_preset_with(
        &mut self,
        server: McpServerConfig,
        known_secret_values: &[&str],
        store: &dyn SecretStore,
    ) -> SecureOutcome {
        let name = server.name().to_string();
        for old in self.mcp_server_presets.iter().filter(|p| p.name() == name) {
            secrets::delete_preset_secrets(old, store);
        }
        self.mcp_server_presets.retain(|p| p.name() != name);
        let keys = secrets::secret_candidates(&server, known_secret_values);
        let mut preset = McpServerPreset::enabled(server);
        let outcome = secrets::secure_preset(&mut preset, &keys, store);
        self.mcp_server_presets.push(preset);
        outcome
    }

    /// Remove the preset at `ix` together with its keyring entries.
    pub fn remove_mcp_preset(&mut self, ix: usize) -> Option<McpServerPreset> {
        self.remove_mcp_preset_with(ix, &*secrets::store())
    }

    pub fn remove_mcp_preset_with(
        &mut self,
        ix: usize,
        store: &dyn SecretStore,
    ) -> Option<McpServerPreset> {
        (ix < self.mcp_server_presets.len()).then(|| {
            let preset = self.mcp_server_presets.remove(ix);
            secrets::delete_preset_secrets(&preset, store);
            preset
        })
    }

    /// Move plain-text secrets of existing presets (by name, see [`secrets::looks_secret`])
    /// into the keyring.
    pub fn secure_plaintext_mcp_secrets_with(&mut self, store: &dyn SecretStore) -> SecureOutcome {
        let mut outcome = SecureOutcome::default();
        for preset in &mut self.mcp_server_presets {
            let keys = secrets::secret_candidates(&preset.server, &[]);
            outcome.add(secrets::secure_preset(preset, &keys, store));
        }
        outcome
    }

    /// Whether a session is pinned for a specific agent scope (or in legacy flat pins).
    pub fn is_session_pinned_for(&self, agent_scope: &str, session_id: &str) -> bool {
        self.pinned_sessions
            .get(agent_scope)
            .is_some_and(|ids| ids.iter().any(|id| id == session_id))
            || self.pinned_session_ids.iter().any(|id| id == session_id)
    }

    /// Toggle a session's pinned state for a specific agent scope.
    /// Returns `true` if the session is now pinned.
    pub fn toggle_pin_session_for(&mut self, agent_scope: &str, session_id: &str) -> bool {
        // If previously stored in the legacy flat list, unpin it from there first.
        if let Some(pos) = self
            .pinned_session_ids
            .iter()
            .position(|id| id == session_id)
        {
            self.pinned_session_ids.remove(pos);
            if let Some(list) = self.pinned_sessions.get_mut(agent_scope) {
                list.retain(|id| id != session_id);
                if list.is_empty() {
                    self.pinned_sessions.remove(agent_scope);
                }
            }
            return false;
        }

        let list = self
            .pinned_sessions
            .entry(agent_scope.to_string())
            .or_default();
        if let Some(pos) = list.iter().position(|id| id == session_id) {
            list.remove(pos);
            if list.is_empty() {
                self.pinned_sessions.remove(agent_scope);
            }
            false
        } else {
            list.push(session_id.to_string());
            true
        }
    }

    /// Remove a session from the pinned list for `agent_scope` (and legacy flat list).
    /// Returns `true` if modified.
    pub fn unpin_session_for(&mut self, agent_scope: &str, session_id: &str) -> bool {
        let mut changed = false;
        let legacy_before = self.pinned_session_ids.len();
        self.pinned_session_ids.retain(|id| id != session_id);
        if self.pinned_session_ids.len() != legacy_before {
            changed = true;
        }
        if let Some(list) = self.pinned_sessions.get_mut(agent_scope) {
            let before = list.len();
            list.retain(|id| id != session_id);
            if list.len() != before {
                changed = true;
            }
            if list.is_empty() {
                self.pinned_sessions.remove(agent_scope);
            }
        }
        changed
    }

    /// Whether a session is pinned in the client sidebar (default global scope).
    #[cfg(test)]
    pub fn is_session_pinned(&self, session_id: &str) -> bool {
        self.is_session_pinned_for("default", session_id)
    }

    /// Toggle a session's pinned state in the default scope.
    #[cfg(test)]
    pub fn toggle_pin_session(&mut self, session_id: &str) -> bool {
        self.toggle_pin_session_for("default", session_id)
    }

    /// Remove a session from the default scope pinned list.
    #[cfg(test)]
    pub fn unpin_session(&mut self, session_id: &str) -> bool {
        self.unpin_session_for("default", session_id)
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: ThemePreference::System,
            font_scale: FontScale::Default,
            session_grouping: SessionGrouping::ByDirectory,
            sidebar_open: true,
            left_dock_width: None,
            bottom_dock_open: false,
            bottom_dock_height: None,
            right_dock_width: None,
            window_width: None,
            window_height: None,
            last_cwd: None,
            default_additional_directories: Vec::new(),
            default_system_prompt: None,
            mcp_server_presets: Vec::new(),
            workspace_mcp_enabled: false,
            workspace_mcp_allow_delegation: false,
            pinned_session_ids: Vec::new(),
            pinned_sessions: BTreeMap::new(),
            collapsed_dir_groups: Vec::new(),
            show_archived_sessions: false,
            filter_sessions_by_cwd: false,
            auto_connect_default_agent: true,
            desktop_notifications: true,
            speech: SpeechSettings::default(),
        }
    }
}

/// Manages loading, mutating, and persisting [`AppSettings`].
#[derive(Debug, Clone)]
pub struct AppSettingsStore {
    path: PathBuf,
    data: AppSettings,
}

impl AppSettingsStore {
    /// Load settings from the platform-standard config path (`settings.json`),
    /// seamlessly falling back to the legacy `chatai/settings.json` on first launch.
    pub fn load_default() -> Self {
        let path = default_settings_path();
        if !path.exists()
            && let Some(legacy) = crate::persistence::legacy_config_file_path("settings.json")
            && legacy.exists()
        {
            let migrated = Self::load_from(legacy);
            return Self {
                path,
                data: migrated.data,
            };
        }
        Self::load_from(path)
    }

    /// Load settings from an explicit path (returns defaults if missing or unreadable).
    pub fn load_from(path: PathBuf) -> Self {
        let data = match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<AppSettings>(&raw) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::warn!("Failed to parse app settings `{}`: {err}", path.display());
                    AppSettings::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => AppSettings::default(),
            Err(err) => {
                tracing::warn!("Failed to read app settings `{}`: {err}", path.display());
                AppSettings::default()
            }
        };
        Self { path, data }
    }

    /// Create an in-memory store with default settings bound to `path` (for tests and `--demo`).
    pub fn empty(path: PathBuf) -> Self {
        Self {
            path,
            data: AppSettings::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn settings(&self) -> &AppSettings {
        &self.data
    }

    pub fn settings_mut(&mut self) -> &mut AppSettings {
        &mut self.data
    }

    /// Persist settings atomically as pretty-printed JSON with a trailing newline.
    pub fn save(&self) -> anyhow::Result<()> {
        crate::persistence::write_json_pretty_atomic(&self.path, &self.data)
    }

    /// One-time migration: move plain-text MCP secrets into the system keyring and save
    /// `settings.json` without them. Values the keyring does not take stay as they are
    /// (`kept_plaintext`).
    pub fn migrate_mcp_secrets(&mut self) -> SecureOutcome {
        self.migrate_mcp_secrets_with(&*secrets::store())
    }

    pub fn migrate_mcp_secrets_with(&mut self, store: &dyn SecretStore) -> SecureOutcome {
        let outcome = self.data.secure_plaintext_mcp_secrets_with(store);
        if outcome.moved > 0 {
            match self.save() {
                Ok(()) => tracing::info!(
                    "Moved {} MCP server secret(s) from `{}` into the system keyring",
                    outcome.moved,
                    self.path.display()
                ),
                Err(err) => tracing::warn!(
                    "Moved MCP secrets into the keyring but could not save `{}`: {err}",
                    self.path.display()
                ),
            }
        }
        outcome
    }
}

/// Platform-appropriate config file path (`settings.json`), alongside `agents.json`.
pub fn default_settings_path() -> PathBuf {
    crate::persistence::config_file_path("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_empty_json_match() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.theme, ThemePreference::System);
        assert!(defaults.sidebar_open);
        assert_eq!(defaults.last_cwd, None);
        assert!(defaults.default_additional_directories.is_empty());
        assert_eq!(defaults.default_system_prompt, None);
        assert!(!defaults.show_archived_sessions);
        assert!(!defaults.filter_sessions_by_cwd);

        let from_empty_json: AppSettings = serde_json::from_str("{}").expect("empty object parses");
        assert_eq!(from_empty_json, defaults);
    }

    #[test]
    fn roundtrips_settings_json() {
        let dir =
            std::env::temp_dir().join(format!("chatai-settings-roundtrip-{}", std::process::id()));
        let path = dir.join("nested").join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut store = AppSettingsStore::load_from(path.clone());
        assert_eq!(store.path(), path.as_path());
        assert_eq!(store.settings(), &AppSettings::default());

        {
            let s = store.settings_mut();
            s.theme = ThemePreference::Dark;
            s.sidebar_open = false;
            s.last_cwd = Some(PathBuf::from("/tmp/project"));
            s.default_additional_directories =
                vec![PathBuf::from("/tmp/shared"), PathBuf::from("/tmp/docs")];
            s.default_system_prompt = Some("Be concise.".to_string());
            s.show_archived_sessions = true;
            s.filter_sessions_by_cwd = true;
        }
        store.save().expect("save settings.json");

        let raw = std::fs::read_to_string(&path).expect("read saved json");
        assert!(raw.ends_with('\n'));
        assert!(raw.contains("\"theme\": \"dark\""));

        let reloaded = AppSettingsStore::load_from(path.clone());
        assert_eq!(reloaded.settings(), store.settings());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_json_falls_back_to_defaults() {
        let dir =
            std::env::temp_dir().join(format!("chatai-settings-invalid-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(&path, "{ not valid json").expect("write invalid json");

        let loaded = AppSettingsStore::load_from(path);
        assert_eq!(loaded.settings(), &AppSettings::default());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_store_starts_with_defaults() {
        let path = PathBuf::from("/tmp/chatai-empty-settings.json");
        let store = AppSettingsStore::empty(path.clone());
        assert_eq!(store.path(), path.as_path());
        assert_eq!(store.settings(), &AppSettings::default());
    }

    #[test]
    fn roundtrips_mcp_server_presets_and_filters_enabled() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-settings-mcp-presets-{}",
            std::process::id()
        ));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut store = AppSettingsStore::load_from(path.clone());
        store.settings_mut().mcp_server_presets = vec![
            McpServerPreset::enabled(McpServerConfig::Stdio {
                name: "fs".into(),
                command: PathBuf::from("npx"),
                args: vec![
                    "-y".into(),
                    "@modelcontextprotocol/server-filesystem".into(),
                ],
                env: Default::default(),
            }),
            McpServerPreset {
                enabled: false,
                server: McpServerConfig::Http {
                    name: "docs".into(),
                    url: "https://mcp.example.com".into(),
                    headers: Default::default(),
                },
                secret_keys: Vec::new(),
            },
            McpServerPreset::enabled(McpServerConfig::Acp {
                name: "local-tunnel".into(),
                command: PathBuf::from("uvx"),
                args: vec!["mcp-server-sqlite".into()],
                env: Default::default(),
            }),
        ];
        store.save().expect("save settings with mcp presets");

        let reloaded = AppSettingsStore::load_from(path.clone());
        assert_eq!(reloaded.settings().mcp_server_presets.len(), 3);
        let enabled = reloaded.settings().enabled_mcp_servers();
        assert_eq!(enabled.len(), 2);
        assert_eq!(enabled[0].name(), "fs");
        assert_eq!(enabled[1].name(), "local-tunnel");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_settings_path(tag: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("agentpool-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (dir.clone(), dir.join("settings.json"))
    }

    fn github_server(token: &str) -> McpServerConfig {
        McpServerConfig::Stdio {
            name: "github".into(),
            command: PathBuf::from("npx"),
            args: vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
            env: BTreeMap::from([
                (
                    "GITHUB_PERSONAL_ACCESS_TOKEN".to_string(),
                    token.to_string(),
                ),
                ("LOG_LEVEL".to_string(), "info".to_string()),
            ]),
        }
    }

    /// A keyring that is not there (headless Linux without a Secret Service).
    struct NoKeyring;

    impl SecretStore for NoKeyring {
        fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
            anyhow::bail!("no secret service")
        }
        fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("no secret service")
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("no secret service")
        }
    }

    #[test]
    fn saved_presets_keep_secrets_in_the_keyring_and_resolve_on_load() {
        let keyring = secrets::MemoryStore::default();
        let (dir, path) = temp_settings_path("mcp-secrets");
        let mut store = AppSettingsStore::load_from(path.clone());
        let outcome =
            store
                .settings_mut()
                .upsert_mcp_preset_with(github_server("ghp_secret"), &[], &keyring);
        assert_eq!(
            outcome,
            SecureOutcome {
                moved: 1,
                kept_plaintext: 0
            }
        );
        // A registry input marked secret is caught by its value, here inside a header template.
        store.settings_mut().upsert_mcp_preset_with(
            McpServerConfig::Http {
                name: "search".into(),
                url: "https://mcp.example.com".into(),
                headers: BTreeMap::from([("X-Search".to_string(), "Key k-123".to_string())]),
            },
            &["k-123"],
            &keyring,
        );
        store.save().expect("save settings");

        let raw = std::fs::read_to_string(&path).expect("read settings.json");
        assert!(
            !raw.contains("ghp_secret") && !raw.contains("k-123"),
            "{raw}"
        );
        assert!(raw.contains("\"secret_keys\""), "{raw}");
        assert_eq!(
            keyring
                .entries()
                .get("mcp/github/env/GITHUB_PERSONAL_ACCESS_TOKEN")
                .map(String::as_str),
            Some("ghp_secret")
        );
        assert_eq!(
            keyring
                .entries()
                .get("mcp/search/header/X-Search")
                .map(String::as_str),
            Some("Key k-123")
        );

        let reloaded = AppSettingsStore::load_from(path);
        let servers = reloaded.settings().enabled_mcp_servers_with(&keyring);
        assert_eq!(servers[0], github_server("ghp_secret"));
        let McpServerConfig::Http { headers, .. } = &servers[1] else {
            panic!("expected http, got {:?}", servers[1]);
        };
        assert_eq!(
            headers.get("X-Search").map(String::as_str),
            Some("Key k-123")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_moves_plaintext_secrets_once_and_saves_without_them() {
        let keyring = secrets::MemoryStore::default();
        let (dir, path) = temp_settings_path("mcp-migrate");
        let mut legacy = AppSettingsStore::load_from(path.clone());
        legacy.settings_mut().mcp_server_presets =
            vec![McpServerPreset::enabled(github_server("ghp_old"))];
        legacy.save().expect("write plain-text settings");
        assert!(std::fs::read_to_string(&path).unwrap().contains("ghp_old"));

        let mut store = AppSettingsStore::load_from(path.clone());
        let outcome = store.migrate_mcp_secrets_with(&keyring);
        assert_eq!(
            outcome,
            SecureOutcome {
                moved: 1,
                kept_plaintext: 0
            }
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("ghp_old"), "{raw}");
        assert!(raw.contains("GITHUB_PERSONAL_ACCESS_TOKEN"), "{raw}");
        assert!(raw.contains("LOG_LEVEL"), "{raw}");

        // Second load: nothing left to move, the server still resolves.
        let mut again = AppSettingsStore::load_from(path);
        assert_eq!(
            again.migrate_mcp_secrets_with(&keyring),
            SecureOutcome::default()
        );
        assert_eq!(
            again.settings().enabled_mcp_servers_with(&keyring),
            vec![github_server("ghp_old")]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_keyring_secrets_stay_in_plain_text() {
        let (dir, path) = temp_settings_path("mcp-no-keyring");
        let mut legacy = AppSettingsStore::load_from(path.clone());
        legacy.settings_mut().mcp_server_presets =
            vec![McpServerPreset::enabled(github_server("ghp_kept"))];
        legacy.save().expect("write plain-text settings");
        let before = std::fs::read_to_string(&path).unwrap();

        let mut store = AppSettingsStore::load_from(path.clone());
        let outcome = store.migrate_mcp_secrets_with(&NoKeyring);
        assert_eq!(
            outcome,
            SecureOutcome {
                moved: 0,
                kept_plaintext: 1
            }
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(
            store.settings().enabled_mcp_servers_with(&NoKeyring),
            vec![github_server("ghp_kept")]
        );

        // Adding a preset falls back the same way.
        let outcome =
            store
                .settings_mut()
                .upsert_mcp_preset_with(github_server("ghp_new"), &[], &NoKeyring);
        assert_eq!(outcome.kept_plaintext, 1);
        assert_eq!(store.settings().mcp_server_presets.len(), 1);
        assert_eq!(
            store.settings().mcp_server_presets[0].server,
            github_server("ghp_new")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_or_replacing_a_preset_deletes_its_keyring_entries() {
        let keyring = secrets::MemoryStore::default();
        let mut settings = AppSettings::default();
        settings.upsert_mcp_preset_with(github_server("ghp_1"), &[], &keyring);
        settings.upsert_mcp_preset_with(
            McpServerConfig::Http {
                name: "github".into(),
                url: "https://api.example.com/mcp".into(),
                headers: BTreeMap::from([("Authorization".to_string(), "Bearer 2".to_string())]),
            },
            &[],
            &keyring,
        );
        assert_eq!(settings.mcp_server_presets.len(), 1);
        assert_eq!(
            keyring.entries().keys().cloned().collect::<Vec<_>>(),
            vec!["mcp/github/header/Authorization".to_string()]
        );

        assert!(settings.remove_mcp_preset_with(1, &keyring).is_none());
        let removed = settings
            .remove_mcp_preset_with(0, &keyring)
            .expect("removed");
        assert_eq!(removed.name(), "github");
        assert!(settings.mcp_server_presets.is_empty());
        assert!(keyring.entries().is_empty());
    }

    #[test]
    fn toggles_unpins_and_persists_pinned_session_ids() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-settings-pinned-sessions-{}",
            std::process::id()
        ));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut store = AppSettingsStore::load_from(path.clone());
        assert!(!store.settings().is_session_pinned("s-1"));
        assert!(store.settings_mut().toggle_pin_session("s-1"));
        assert!(store.settings_mut().toggle_pin_session("s-2"));
        assert!(store.settings().is_session_pinned("s-1"));
        assert!(store.settings().is_session_pinned("s-2"));
        store.save().expect("save pinned sessions");

        let mut reloaded = AppSettingsStore::load_from(path.clone());
        assert!(reloaded.settings().is_session_pinned("s-1"));
        assert!(reloaded.settings().is_session_pinned("s-2"));
        assert!(!reloaded.settings_mut().toggle_pin_session("s-1"));
        assert!(!reloaded.settings().is_session_pinned("s-1"));
        assert!(reloaded.settings_mut().unpin_session("s-2"));
        assert!(!reloaded.settings_mut().unpin_session("s-2"));
        assert!(reloaded.settings().pinned_sessions.is_empty());

        // Scoped pins isolate identical session IDs across distinct agents
        assert!(
            reloaded
                .settings_mut()
                .toggle_pin_session_for("agent-a", "s-1")
        );
        assert!(reloaded.settings().is_session_pinned_for("agent-a", "s-1"));
        assert!(!reloaded.settings().is_session_pinned_for("agent-b", "s-1"));

        // Legacy flat pinned_session_ids still deserialize and unpin cleanly
        let legacy: AppSettings =
            serde_json::from_str(r#"{"pinned_session_ids":["legacy-1"]}"#).unwrap();
        assert!(legacy.is_session_pinned_for("agent-a", "legacy-1"));
        let mut legacy = legacy;
        assert!(!legacy.toggle_pin_session_for("agent-a", "legacy-1"));
        assert!(!legacy.is_session_pinned_for("agent-a", "legacy-1"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrips_speech_settings_and_omits_defaults() {
        let defaults = AppSettings::default();
        let default_json = serde_json::to_string(&defaults).expect("serialize default");
        assert!(
            !default_json.contains("\"speech\""),
            "default speech settings should be omitted from json"
        );

        let dir =
            std::env::temp_dir().join(format!("agentpool-settings-speech-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut store = AppSettingsStore::load_from(path.clone());
        store.settings_mut().speech = SpeechSettings {
            backend: SpeechBackend::OpenAiCompatible,
            endpoint_url: GROQ_STT_ENDPOINT.into(),
            model: GROQ_STT_MODEL.into(),
            api_key: Some("gsk_test_123".into()),
            language: Some("en".into()),
        };
        store.save().expect("save speech settings");

        let reloaded = AppSettingsStore::load_from(path);
        assert_eq!(
            reloaded.settings().speech.backend,
            SpeechBackend::OpenAiCompatible
        );
        assert_eq!(reloaded.settings().speech.endpoint_url, GROQ_STT_ENDPOINT);
        assert_eq!(reloaded.settings().speech.model, GROQ_STT_MODEL);
        assert_eq!(
            reloaded.settings().speech.api_key.as_deref(),
            Some("gsk_test_123")
        );
        assert_eq!(reloaded.settings().speech.language.as_deref(), Some("en"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
