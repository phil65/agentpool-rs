//! Persistent, GPUI-free application settings (`settings.json`).
//!
//! Stored alongside `agents.json` in the platform-standard `chatai` config directory.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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

fn default_true() -> bool {
    true
}

/// Persistent user preferences serialized to `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default = "default_true")]
    pub sidebar_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_additional_directories: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_system_prompt: Option<String>,
    #[serde(default)]
    pub show_archived_sessions: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: ThemePreference::System,
            sidebar_open: true,
            last_cwd: None,
            default_additional_directories: Vec::new(),
            default_system_prompt: None,
            show_archived_sessions: false,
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
    /// Load settings from the platform-standard config path (`settings.json`).
    pub fn load_default() -> Self {
        Self::load_from(default_settings_path())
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

    /// Create an in-memory store with default settings bound to `path` (primarily for tests).
    #[cfg(test)]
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

    /// Persist settings as pretty-printed JSON with a trailing newline, creating parent directories if needed.
    pub fn save(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.data)?;
        std::fs::write(&self.path, format!("{json}\n"))?;
        Ok(())
    }
}

/// Platform-appropriate config file path (`settings.json`), alongside `agents.json`.
pub fn default_settings_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("chatai")
                .join("settings.json");
        }
    }

    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("chatai").join("settings.json");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("chatai").join("settings.json");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("chatai")
                .join("settings.json");
        }
    }

    PathBuf::from("chatai-settings.json")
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

        let from_empty_json: AppSettings = serde_json::from_str("{}").expect("empty object parses");
        assert_eq!(from_empty_json, defaults);
    }

    #[test]
    fn roundtrips_settings_json() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-settings-roundtrip-{}",
            std::process::id()
        ));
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
            s.default_additional_directories = vec![
                PathBuf::from("/tmp/shared"),
                PathBuf::from("/tmp/docs"),
            ];
            s.default_system_prompt = Some("Be concise.".to_string());
            s.show_archived_sessions = true;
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
        let dir = std::env::temp_dir().join(format!(
            "chatai-settings-invalid-{}",
            std::process::id()
        ));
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
}
