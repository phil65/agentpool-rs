//! Persistent, GPUI-free ACP agent profile catalog (`agents.json`).
//!
//! Modeled after Zed's `agent_servers` and `agent_client_protocol::AcpAgentConfig`
//! with a tagged [`AgentSource`] enum so Milestone 2 (official ACP Registry
//! installs) plugs in cleanly without migrating existing user configs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agent_client_protocol::{AcpAgent, AcpAgentConfig};
use serde::{Deserialize, Serialize};

/// A user-configured ACP agent entry persisted in `agents.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: String,
    pub name: String,
    pub source: AgentSource,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_config_options: BTreeMap<String, serde_json::Value>,
}

/// How an [`AgentProfile`] is launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentSource {
    /// Locally configured executable/wrapper command, arguments, and environment overrides.
    Custom {
        command: PathBuf,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Forward-compatible entry for agents installed via the official ACP Registry (Milestone 2).
    Registry {
        registry_id: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

impl AgentProfile {
    /// Construct a custom command-based agent profile.
    pub fn custom(
        id: impl Into<String>,
        name: impl Into<String>,
        command: impl Into<PathBuf>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            source: AgentSource::Custom { command: command.into(), args, env },
            default_config_options: BTreeMap::new(),
        }
    }

    /// Construct an ACP Registry-backed agent profile.
    pub fn registry(
        id: impl Into<String>,
        name: impl Into<String>,
        registry_id: impl Into<String>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            source: AgentSource::Registry {
                registry_id: registry_id.into(),
                env,
            },
            default_config_options: BTreeMap::new(),
        }
    }

    /// Human-readable one-line command summary for lists and tooltips.
    pub fn display_command(&self) -> String {
        match &self.source {
            AgentSource::Custom { command, args, .. } => {
                format_command_preview(command, args)
            }
            AgentSource::Registry { registry_id, .. } => format!("registry:{registry_id}"),
        }
    }

    /// Convert this profile into an [`AgentLaunchTarget`] ready for the ACP worker.
    pub fn to_launch_target(&self) -> anyhow::Result<AgentLaunchTarget> {
        match &self.source {
            AgentSource::Custom { command, args, env } => Ok(AgentLaunchTarget::Profile {
                name: self.name.clone(),
                command: command.clone(),
                args: args.clone(),
                env: env.clone(),
            }),
            AgentSource::Registry { registry_id, env } => Ok(AgentLaunchTarget::Registry {
                name: self.name.clone(),
                registry_id: registry_id.clone(),
                env: env.clone(),
            }),
        }
    }
}

/// Launch specification sent from the frontend to the ACP v2 worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLaunchTarget {
    /// Ad-hoc command string (e.g. `--agent`, `ACP_AGENT`, or quick command input).
    CommandLine(String),
    /// Structured profile launch with explicit executable, args, and env map.
    Profile {
        name: String,
        command: PathBuf,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    /// Official ACP Registry entry resolved (and binary-installed if needed) on connect.
    Registry {
        name: String,
        registry_id: String,
        env: BTreeMap<String, String>,
    },
}

impl AgentLaunchTarget {
    /// Build an `agent_client_protocol::AcpAgent` subprocess handle.
    pub fn to_acp_agent(&self) -> anyhow::Result<AcpAgent> {
        match self {
            Self::CommandLine(cmd) => cmd
                .parse::<AcpAgent>()
                .map_err(|e| anyhow::anyhow!("Invalid agent command `{cmd}`: {e}")),
            Self::Profile {
                command, args, env, ..
            } => {
                if command.as_os_str().is_empty() {
                    anyhow::bail!("Agent profile command cannot be empty");
                }
                let cfg = AcpAgentConfig::new(command.clone())
                    .args(args.clone())
                    .envs(env.clone());
                Ok(AcpAgent::new(cfg))
            }
            Self::Registry { registry_id, .. } => {
                anyhow::bail!(
                    "Registry agent `{registry_id}` must be resolved via ACP Registry before spawning"
                )
            }
        }
    }

    /// Human-readable label shown while connecting.
    pub fn display_label(&self) -> String {
        match self {
            Self::CommandLine(cmd) => cmd.clone(),
            Self::Profile { name, .. } | Self::Registry { name, .. } => name.clone(),
        }
    }

    /// Base command string used for terminal auth display & execution.
    pub fn base_command(&self) -> String {
        match self {
            Self::CommandLine(cmd) => cmd.clone(),
            Self::Profile { command, args, .. } => format_command_preview(command, args),
            Self::Registry { registry_id, .. } => format!("registry:{registry_id}"),
        }
    }

    /// Extra environment variables configured on this launch target.
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        match self {
            Self::CommandLine(_) => Vec::new(),
            Self::Profile { env, .. } | Self::Registry { env, .. } => {
                env.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
        }
    }
}

/// On-disk JSON format for `agents.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfilesFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    #[serde(default)]
    pub agents: Vec<AgentProfile>,
}

/// Manages loading, mutating, and persisting [`AgentProfilesFile`].
#[derive(Debug, Clone)]
pub struct AgentProfileStore {
    path: PathBuf,
    data: AgentProfilesFile,
}

impl AgentProfileStore {
    /// Load profiles from the platform-standard config path (`agents.json`).
    pub fn load_default() -> Self {
        Self::load_from(default_config_path())
    }

    /// Load profiles from an explicit path (returns an empty catalog if missing).
    pub fn load_from(path: PathBuf) -> Self {
        let data = match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<AgentProfilesFile>(&raw) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::warn!("Failed to parse agent profiles `{}`: {err}", path.display());
                    AgentProfilesFile::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => AgentProfilesFile::default(),
            Err(err) => {
                tracing::warn!("Failed to read agent profiles `{}`: {err}", path.display());
                AgentProfilesFile::default()
            }
        };
        Self { path, data }
    }

    /// Create an empty in-memory store bound to `path` (primarily for tests).
    #[cfg(test)]
    pub fn empty(path: PathBuf) -> Self {
        Self {
            path,
            data: AgentProfilesFile::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn profiles(&self) -> &[AgentProfile] {
        &self.data.agents
    }

    pub fn default_agent_id(&self) -> Option<&str> {
        self.data.default_agent.as_deref()
    }

    pub fn find(&self, id: &str) -> Option<&AgentProfile> {
        self.data.agents.iter().find(|p| p.id == id)
    }

    pub fn find_by_registry_id(&self, registry_id: &str) -> Option<&AgentProfile> {
        self.data.agents.iter().find(|p| {
            matches!(
                &p.source,
                AgentSource::Registry { registry_id: rid, .. } if rid == registry_id
            )
        })
    }

    pub fn default_profile(&self) -> Option<&AgentProfile> {
        self.data
            .default_agent
            .as_deref()
            .and_then(|id| self.find(id))
            .or_else(|| self.data.agents.first())
    }

    /// Insert a new profile or replace an existing profile with the same `id`.
    pub fn upsert(&mut self, profile: AgentProfile) {
        if let Some(existing) = self.data.agents.iter_mut().find(|p| p.id == profile.id) {
            *existing = profile;
        } else {
            if self.data.default_agent.is_none() {
                self.data.default_agent = Some(profile.id.clone());
            }
            self.data.agents.push(profile);
        }
    }

    /// Remove a profile by `id`. Updates `default_agent` if it pointed to the removed profile.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.data.agents.len();
        self.data.agents.retain(|p| p.id != id);
        let removed = self.data.agents.len() != before;
        if removed && self.data.default_agent.as_deref() == Some(id) {
            self.data.default_agent = self.data.agents.first().map(|p| p.id.clone());
        }
        removed
    }

    /// Set or clear the default profile ID.
    pub fn set_default(&mut self, id: Option<String>) {
        if let Some(ref target) = id
            && self.find(target).is_none()
        {
            return;
        }
        self.data.default_agent = id;
    }

    /// Generate a unique slug ID derived from a display name.
    pub fn unique_id_for_name(&self, name: &str) -> String {
        let base = slugify(name);
        if self.find(&base).is_none() {
            return base;
        }
        for n in 2..10_000 {
            let candidate = format!("{base}-{n}");
            if self.find(&candidate).is_none() {
                return candidate;
            }
        }
        format!("{base}-{}", self.data.agents.len() + 1)
    }

    /// Persist the catalog as pretty-printed JSON, creating parent directories if needed.
    pub fn save(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.data)?;
        std::fs::write(&self.path, format!("{json}\n"))?;
        Ok(())
    }
}

/// Platform-appropriate config file path (`agents.json`).
pub fn default_config_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("chatai")
                .join("agents.json");
        }
    }

    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("chatai").join("agents.json");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("chatai").join("agents.json");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("chatai")
                .join("agents.json");
        }
    }

    PathBuf::from("chatai-agents.json")
}

/// Parse a space-separated argument line with basic single/double quote support.
pub fn parse_args_line(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// Format an argument list back into a single shell-like input line.
pub fn format_args_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", arg.replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse newline-delimited `KEY=VALUE` environment variables (ignoring empty lines and `#` comments).
pub fn parse_env_lines(input: &str) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            return Err(format!(
                "Line {} must be `KEY=VALUE`: `{line}`",
                idx + 1
            ));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(format!("Line {} has an empty variable name", idx + 1));
        }
        env.insert(key.to_string(), val.trim().to_string());
    }
    Ok(env)
}

/// Format an environment map into sorted `KEY=VALUE` lines for editing.
pub fn format_env_lines(env: &BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_command_preview(command: &Path, args: &[String]) -> String {
    let cmd = command.display().to_string();
    if args.is_empty() {
        cmd
    } else {
        format!("{cmd} {}", format_args_line(args))
    }
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "agent".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_profiles_json_and_handles_default_and_delete() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-profiles-test-{}",
            std::process::id()
        ));
        let path = dir.join("agents.json");
        let _ = std::fs::remove_dir_all(&dir);

        let mut store = AgentProfileStore::load_from(path.clone());
        assert!(store.profiles().is_empty());

        let mut env = BTreeMap::new();
        env.insert("RUST_LOG".into(), "info".into());
        let id1 = store.unique_id_for_name("Claude Code (ACP)");
        assert_eq!(id1, "claude-code-acp");

        store.upsert(AgentProfile::custom(
            id1.clone(),
            "Claude Code (ACP)",
            "claude-agent-acp",
            vec!["--stdio".into()],
            env,
        ));
        assert_eq!(store.default_agent_id(), Some("claude-code-acp"));

        let id2 = store.unique_id_for_name("Claude Code (ACP)");
        assert_eq!(id2, "claude-code-acp-2");
        store.upsert(AgentProfile::custom(
            id2.clone(),
            "AgentPool",
            "uvx",
            vec!["agentpool".into(), "serve-acp".into()],
            BTreeMap::new(),
        ));
        store.set_default(Some(id2.clone()));
        store.save().expect("save agents.json");

        let reloaded = AgentProfileStore::load_from(path.clone());
        assert_eq!(reloaded.profiles().len(), 2);
        assert_eq!(reloaded.default_agent_id(), Some(id2.as_str()));
        let first = reloaded.find(&id1).unwrap();
        assert_eq!(first.display_command(), "claude-agent-acp --stdio");
        assert!(first.to_launch_target().unwrap().to_acp_agent().is_ok());

        let mut mutated = reloaded;
        assert!(mutated.remove(&id2));
        assert_eq!(mutated.default_agent_id(), Some(id1.as_str()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_registry_variant_forward_compatibly() {
        let json = r#"{
            "default_agent": "codex",
            "agents": [
                {
                    "id": "codex",
                    "name": "Codex",
                    "source": {
                        "type": "registry",
                        "registry_id": "openai/codex-acp",
                        "env": { "OPENAI_API_KEY": "sk-test" }
                    }
                }
            ]
        }"#;
        let parsed: AgentProfilesFile = serde_json::from_str(json).expect("valid registry JSON");
        assert_eq!(parsed.agents.len(), 1);
        assert_eq!(parsed.agents[0].display_command(), "registry:openai/codex-acp");
        assert!(matches!(
            parsed.agents[0].to_launch_target().unwrap(),
            AgentLaunchTarget::Registry { registry_id, .. } if registry_id == "openai/codex-acp"
        ));
    }

    #[test]
    fn parses_quoted_args_and_env_lines() {
        let args = parse_args_line(r#"serve-acp --name "my agent" --flag 'a b'"#);
        assert_eq!(args, vec!["serve-acp", "--name", "my agent", "--flag", "a b"]);
        assert_eq!(
            format_args_line(&args),
            r#"serve-acp --name "my agent" --flag "a b""#
        );

        let env = parse_env_lines("# comment\nFOO=bar\nAPI_KEY=abc=123\n\n").unwrap();
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(env.get("API_KEY").map(String::as_str), Some("abc=123"));
        assert!(parse_env_lines("INVALID_LINE").is_err());
    }
}
