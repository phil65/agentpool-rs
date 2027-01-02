//! Persistent, GPUI-free ACP agent profile catalog (`agents.json`).
//!
//! Modeled after Zed's `agent_servers` and `agent_client_protocol::AcpAgentConfig`
//! with a tagged [`AgentSource`] enum so Milestone 2 (official ACP Registry
//! installs) plugs in cleanly without migrating existing user configs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::auto_approve::auto_approve_args;
use crate::persistence::{Stamp, stamp};
use crate::secrets::{self, SecretKind, SecretLocation, SecretWrites, Settled, WriteResult};
use agent_client_protocol::{AcpAgent, AcpAgentConfig};
use serde::{Deserialize, Serialize};

/// A user-configured ACP agent entry persisted in `agents.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: String,
    pub name: String,
    /// Optional local icon override. Registry profiles otherwise use their registry icon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_path: Option<PathBuf>,
    pub source: AgentSource,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_config_options: BTreeMap<String, serde_json::Value>,
    /// Settings of the agent's own for every session that is opened, sent as `_meta` of ACP's
    /// `session/new` or `session/fork`. What a prompt gives is laid over it. No secrets: the
    /// file is plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Map<String, serde_json::Value>>,
    /// Offer the built-in `agentpool-local` MCP server (files and shell of this machine, with
    /// approval for writes and commands) to this agent. Meant for remote agents: ACP v2 has
    /// no client file system or terminals.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_tools: bool,
    /// With `local_tools`: leave approvals to the agent (its own permission requests)
    /// instead of asking in agentpool-rs before writes and commands. For agents the user
    /// trusts; the directory limits, timeouts and output caps still apply.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_tools_trust_agent: bool,
    /// Turned off by the user: it stays saved, but is not started and nobody can use it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// Who answers its permission requests, after the hooks. Read from the file for each request.
    #[serde(default, skip_serializing_if = "Permissions::is_ask")]
    pub permissions: Permissions,
    /// Env vars (custom / registry) or headers (remote) whose values live in the system
    /// keyring (`agent/<id>/<env|header>/<KEY>`, see [`crate::secrets`]) and are left out of
    /// `source`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_keys: Vec<String>,
    /// Remote: the bearer token lives in the system keyring (`agent/<id>/token`) and
    /// `bearer_token` is empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bearer_token_in_keyring: bool,
}

/// Who answers an agent's permission requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", from = "serde_json::Value")]
pub enum Permissions {
    /// The user.
    #[default]
    Ask,
    /// Nobody: what the agent wants is allowed. What looks like a choice still goes to the user.
    Allow,
}

impl Permissions {
    fn is_ask(&self) -> bool {
        *self == Self::Ask
    }
}

impl From<serde_json::Value> for Permissions {
    /// Written by hand, so a typo must not cost the whole file.
    fn from(value: serde_json::Value) -> Self {
        if value == "allow" {
            Self::Allow
        } else {
            Self::Ask
        }
    }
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
        /// Start the agent with its auto-approve flag ([`auto_approve_args`]), so it skips its
        /// own permission prompts. Ignored for agents without a known flag.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_approve: bool,
    },
    /// Remote ACP server reachable over WebSocket (`ws://`/`wss://`) or Streamable HTTP/SSE (`http://`/`https://`).
    Remote {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer_token: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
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
            icon_path: None,
            source: AgentSource::Custom {
                command: command.into(),
                args,
                env,
            },
            default_config_options: BTreeMap::new(),
            meta: None,
            local_tools: false,
            local_tools_trust_agent: false,
            disabled: false,
            permissions: Permissions::Ask,
            secret_keys: Vec::new(),
            bearer_token_in_keyring: false,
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
            icon_path: None,
            source: AgentSource::Registry {
                registry_id: registry_id.into(),
                env,
                auto_approve: false,
            },
            default_config_options: BTreeMap::new(),
            meta: None,
            local_tools: false,
            local_tools_trust_agent: false,
            disabled: false,
            permissions: Permissions::Ask,
            secret_keys: Vec::new(),
            bearer_token_in_keyring: false,
        }
    }

    /// Whether this is a registry profile with auto-approve switched on.
    pub fn auto_approve(&self) -> bool {
        matches!(
            self.source,
            AgentSource::Registry {
                auto_approve: true,
                ..
            }
        )
    }

    /// Switch auto-approve on or off (registry profiles only; a no-op otherwise).
    pub fn set_auto_approve(&mut self, enabled: bool) {
        if let AgentSource::Registry { auto_approve, .. } = &mut self.source {
            *auto_approve = enabled;
        }
    }

    /// Construct a remote WebSocket / Streamable HTTP ACP agent profile.
    pub fn remote(
        id: impl Into<String>,
        name: impl Into<String>,
        url: impl Into<String>,
        bearer_token: Option<String>,
        headers: BTreeMap<String, String>,
    ) -> Self {
        let bearer_token = bearer_token.and_then(|t| {
            let trimmed = t.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        });
        Self {
            id: id.into(),
            name: name.into(),
            icon_path: None,
            source: AgentSource::Remote {
                url: url.into().trim().to_string(),
                bearer_token,
                headers,
            },
            default_config_options: BTreeMap::new(),
            meta: None,
            local_tools: false,
            local_tools_trust_agent: false,
            disabled: false,
            permissions: Permissions::Ask,
            secret_keys: Vec::new(),
            bearer_token_in_keyring: false,
        }
    }

    /// Human-readable one-line command summary for lists and tooltips.
    pub fn display_command(&self) -> String {
        match &self.source {
            AgentSource::Custom { command, args, .. } => format_command_preview(command, args),
            AgentSource::Registry { registry_id, .. } => format!("registry:{registry_id}"),
            AgentSource::Remote { url, .. } => url.clone(),
        }
    }

    /// Env vars (custom / registry) or headers (remote): where [`secret_keys`](Self::secret_keys)
    /// point.
    fn secret_kind(&self) -> SecretKind {
        match self.source {
            AgentSource::Custom { .. } | AgentSource::Registry { .. } => SecretKind::Env,
            AgentSource::Remote { .. } => SecretKind::Header,
        }
    }

    fn secret_map_mut(&mut self) -> &mut BTreeMap<String, String> {
        match &mut self.source {
            AgentSource::Custom { env, .. } | AgentSource::Registry { env, .. } => env,
            AgentSource::Remote { headers, .. } => headers,
        }
    }

    fn location(&self, kind: SecretKind, key: &str) -> SecretLocation {
        SecretLocation::Agent {
            profile: self.id.clone(),
            kind,
            key: key.to_string(),
        }
    }

    /// Keyring values this profile's launch target needs (`SessionSetupOptions::secret_refs`
    /// of its `Connect` request).
    pub fn secret_refs(&self) -> Vec<SecretLocation> {
        let kind = self.secret_kind();
        let mut refs: Vec<_> = self
            .secret_keys
            .iter()
            .map(|key| self.location(kind, key))
            .collect();
        if self.bearer_token_in_keyring && matches!(self.source, AgentSource::Remote { .. }) {
            refs.push(self.location(SecretKind::Token, ""));
        }
        refs
    }

    /// Plain-text secrets of this profile: secret-looking env vars / headers (or values
    /// containing one of `known_secret_values`) and a remote bearer token.
    pub fn plaintext_secrets(&self, known_secret_values: &[&str]) -> Vec<(SecretLocation, String)> {
        let kind = self.secret_kind();
        let (map, token) = match &self.source {
            AgentSource::Custom { env, .. } | AgentSource::Registry { env, .. } => (env, None),
            AgentSource::Remote {
                headers,
                bearer_token,
                ..
            } => (headers, bearer_token.as_deref()),
        };
        let mut found: Vec<_> = secrets::secret_entries(map, known_secret_values)
            .into_iter()
            .filter(|key| !self.secret_keys.contains(key))
            .map(|key| (self.location(kind, &key), map[&key].clone()))
            .collect();
        if let Some(token) = token.filter(|t| !t.trim().is_empty()) {
            found.push((self.location(SecretKind::Token, ""), token.to_string()));
        }
        found
    }

    /// Take the plain-text secrets out of this profile right away and return the writes
    /// that put them into the keyring. No keyring access.
    pub fn take_secrets(&mut self, known_secret_values: &[&str]) -> SecretWrites {
        let mut writes = SecretWrites::default();
        for (location, value) in self.plaintext_secrets(known_secret_values) {
            let SecretLocation::Agent { kind, key, .. } = &location else {
                continue;
            };
            match kind {
                SecretKind::Token => {
                    if let AgentSource::Remote { bearer_token, .. } = &mut self.source {
                        *bearer_token = None;
                        self.bearer_token_in_keyring = true;
                    }
                }
                _ => {
                    self.secret_map_mut().remove(key);
                    self.secret_keys.push(key.clone());
                }
            }
            writes.set.push((location, value));
        }
        writes
    }

    /// The env vars (custom / registry) or headers (remote) as an edit form shows them: values
    /// in the keyring as [`secrets::MASK`].
    pub fn masked_secret_map(&self) -> BTreeMap<String, String> {
        let mut map = match &self.source {
            AgentSource::Custom { env, .. } | AgentSource::Registry { env, .. } => env.clone(),
            AgentSource::Remote { headers, .. } => headers.clone(),
        };
        for key in &self.secret_keys {
            map.insert(key.clone(), secrets::MASK.to_string());
        }
        map
    }

    /// The bearer token as an edit form shows it: [`secrets::MASK`] when it is in the keyring.
    pub fn masked_bearer_token(&self) -> String {
        match &self.source {
            AgentSource::Remote { .. } if self.bearer_token_in_keyring => secrets::MASK.to_string(),
            AgentSource::Remote { bearer_token, .. } => bearer_token.clone().unwrap_or_default(),
            _ => String::new(),
        }
    }

    /// Keep the keyring values of `old`, the profile this edit replaces, where the edit form
    /// left them masked ([`masked_secret_map`](Self::masked_secret_map),
    /// [`masked_bearer_token`](Self::masked_bearer_token)): such entries leave the plain-text
    /// map and stay keyring references, so [`AgentProfileStore::upsert_secured`] neither
    /// rewrites nor deletes them. A masked value `old` has no keyring entry for (the form
    /// switched between local and remote, or a key was renamed) is an error naming it.
    pub fn keep_masked_secrets(&mut self, old: &AgentProfile) -> Result<(), String> {
        let same_kind = old.secret_kind() == self.secret_kind();
        let masked: Vec<String> = match &self.source {
            AgentSource::Custom { env, .. } | AgentSource::Registry { env, .. } => env,
            AgentSource::Remote { headers, .. } => headers,
        }
        .iter()
        .filter(|(_, value)| value.trim() == secrets::MASK)
        .map(|(key, _)| key.clone())
        .collect();
        for key in masked {
            if !same_kind || !old.secret_keys.contains(&key) {
                return Err(format!("Enter the value of `{key}` again."));
            }
            self.secret_map_mut().remove(&key);
            if !self.secret_keys.contains(&key) {
                self.secret_keys.push(key);
            }
        }
        if let AgentSource::Remote { bearer_token, .. } = &mut self.source
            && bearer_token.as_deref().map(str::trim) == Some(secrets::MASK)
        {
            if !(old.bearer_token_in_keyring && matches!(old.source, AgentSource::Remote { .. })) {
                return Err("Enter the bearer token again.".into());
            }
            *bearer_token = None;
            self.bearer_token_in_keyring = true;
        }
        Ok(())
    }

    /// Apply the outcome of a keyring write of this profile (see [`secrets::settle_entry`]).
    fn settle(&mut self, kind: SecretKind, key: &str, value: &str, stored: bool) -> Settled {
        if kind == SecretKind::Token {
            let AgentSource::Remote { bearer_token, .. } = &mut self.source else {
                return if stored {
                    Settled::Orphaned
                } else {
                    Settled::Unchanged
                };
            };
            return secrets::settle_value(
                bearer_token,
                &mut self.bearer_token_in_keyring,
                value,
                stored,
            );
        }
        if kind != self.secret_kind() {
            return if stored {
                Settled::Orphaned
            } else {
                Settled::Unchanged
            };
        }
        let mut keys = std::mem::take(&mut self.secret_keys);
        let settled = secrets::settle_entry(self.secret_map_mut(), &mut keys, key, value, stored);
        self.secret_keys = keys;
        settled
    }

    /// Convert this profile into an [`AgentLaunchTarget`] ready for the ACP worker. Values
    /// in the keyring are not part of it: send [`secret_refs`](Self::secret_refs) along.
    pub fn to_launch_target(&self) -> anyhow::Result<AgentLaunchTarget> {
        match &self.source {
            AgentSource::Custom { command, args, env } => Ok(AgentLaunchTarget::Profile {
                name: self.name.clone(),
                command: command.clone(),
                args: args.clone(),
                env: env.clone(),
            }),
            AgentSource::Registry {
                registry_id,
                env,
                auto_approve,
            } => Ok(AgentLaunchTarget::Registry {
                name: self.name.clone(),
                registry_id: registry_id.clone(),
                env: env.clone(),
                extra_args: auto_approve
                    .then(|| auto_approve_args(registry_id))
                    .flatten()
                    .map(|args| args.iter().map(|a| a.to_string()).collect())
                    .unwrap_or_default(),
            }),
            AgentSource::Remote {
                url,
                bearer_token,
                headers,
            } => Ok(AgentLaunchTarget::Remote {
                name: self.name.clone(),
                url: url.clone(),
                bearer_token: bearer_token.clone(),
                headers: headers.clone(),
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
        /// Appended to the resolved command's arguments (e.g. the auto-approve flag).
        extra_args: Vec<String>,
    },
    /// Remote ACP server connected over WebSocket (`ws://`/`wss://`) or Streamable HTTP/SSE (`http://`/`https://`).
    Remote {
        name: String,
        url: String,
        bearer_token: Option<String>,
        headers: BTreeMap<String, String>,
    },
    /// An agent of the shared `agentpool-mcp serve` for the profile file `agents`.
    Shared {
        name: String,
        agents: PathBuf,
        /// The ID of its profile.
        agent: String,
    },
}

impl AgentLaunchTarget {
    /// Append `extra` to the launched command's arguments (local launch targets only).
    pub fn with_extra_args(mut self, extra: Vec<String>) -> Self {
        if extra.is_empty() {
            return self;
        }
        match &mut self {
            Self::Profile { args, .. } => args.extend(extra),
            Self::Registry { extra_args, .. } => extra_args.extend(extra),
            Self::CommandLine(cmd) => {
                for arg in extra {
                    cmd.push(' ');
                    cmd.push_str(&arg);
                }
            }
            Self::Remote { .. } | Self::Shared { .. } => {}
        }
        self
    }

    /// Parse a quick-connect input string, automatically routing `ws://`, `wss://`, `http://`,
    /// and `https://` URLs to [`AgentLaunchTarget::Remote`] and everything else to
    /// [`AgentLaunchTarget::CommandLine`].
    pub fn from_quick_input(raw: &str) -> Self {
        let trimmed = raw.trim();
        if is_remote_acp_url(trimmed) {
            Self::Remote {
                name: trimmed.to_string(),
                url: trimmed.to_string(),
                bearer_token: None,
                headers: BTreeMap::new(),
            }
        } else {
            Self::CommandLine(trimmed.to_string())
        }
    }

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
            Self::Remote { url, .. } => {
                anyhow::bail!(
                    "Remote ACP endpoint `{url}` connects over HTTP/WebSocket rather than a local subprocess"
                )
            }
            Self::Shared { agent, .. } => {
                anyhow::bail!("`{agent}` is a process of the shared server")
            }
        }
    }

    /// Human-readable label shown while connecting.
    pub fn display_label(&self) -> String {
        match self {
            Self::CommandLine(cmd) => cmd.clone(),
            Self::Profile { name, .. }
            | Self::Registry { name, .. }
            | Self::Remote { name, .. }
            | Self::Shared { name, .. } => name.clone(),
        }
    }

    /// Base command string used for terminal auth display & execution.
    pub fn base_command(&self) -> String {
        match self {
            Self::CommandLine(cmd) => cmd.clone(),
            Self::Profile { command, args, .. } => format_command_preview(command, args),
            Self::Registry { registry_id, .. } => format!("registry:{registry_id}"),
            Self::Remote { url, .. } => url.clone(),
            Self::Shared { agent, .. } => format!("shared:{agent}"),
        }
    }

    /// Extra environment variables configured on this launch target.
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        match self {
            Self::CommandLine(_) | Self::Remote { .. } | Self::Shared { .. } => Vec::new(),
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

/// Manages loading, mutating, and persisting the on-disk `agents.json` profile catalog.
#[derive(Debug, Clone)]
pub struct AgentProfileStore {
    path: PathBuf,
    data: AgentProfilesFile,
    /// The file as it was last read or written.
    seen: Option<Stamp>,
}

impl AgentProfileStore {
    /// Load profiles from the platform-standard config path (`agents.json`),
    /// seamlessly falling back to the legacy `chatai/agents.json` on first launch.
    pub fn load_default() -> Self {
        let path = default_config_path();
        if !path.exists()
            && let Some(legacy) = crate::persistence::legacy_config_file_path("agents.json")
            && legacy.exists()
        {
            let migrated = Self::load_from(legacy);
            return Self {
                path,
                data: migrated.data,
                seen: None,
            };
        }
        Self::load_from(path)
    }

    /// Load profiles from an explicit path. Returns an empty catalog if the file is missing or
    /// cannot be used; the latter is kept under another name
    /// (see [`load_json_or_default`](crate::persistence::load_json_or_default)).
    pub fn load_from(path: PathBuf) -> Self {
        let seen = stamp(&path);
        let data = crate::persistence::load_json_or_default(&path);
        Self { path, data, seen }
    }

    /// Create an empty in-memory store bound to `path` (for tests and `--demo`).
    pub fn empty(path: PathBuf) -> Self {
        Self {
            path,
            data: AgentProfilesFile::default(),
            seen: None,
        }
    }

    /// Take over what others have written to the file since it was last read or saved here. Returns
    /// whether that changed anything. If the file is gone or can't be used, the profiles stay.
    pub fn refresh(&mut self) -> anyhow::Result<bool> {
        let now = stamp(&self.path);
        if now.is_none() || now == self.seen {
            return Ok(false);
        }
        let data = serde_json::from_slice(&std::fs::read(&self.path)?)?;
        self.seen = now;
        let changed = self.data != data;
        self.data = data;
        Ok(changed)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn profiles(&self) -> &[AgentProfile] {
        &self.data.agents
    }

    /// The profiles that are not turned off.
    pub fn enabled(&self) -> impl Iterator<Item = &AgentProfile> {
        self.data.agents.iter().filter(|p| !p.disabled)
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

    /// The profile set as the default, or the first one if that is turned off.
    pub fn default_profile(&self) -> Option<&AgentProfile> {
        let id = self.data.default_agent.as_deref();
        self.enabled()
            .find(|p| Some(p.id.as_str()) == id)
            .or_else(|| self.enabled().next())
    }

    /// Turn a profile on or off.
    pub fn set_disabled(&mut self, id: &str, disabled: bool) {
        if let Some(profile) = self.data.agents.iter_mut().find(|p| p.id == id) {
            profile.disabled = disabled;
        }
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

    /// Insert or replace a profile like [`upsert`](Self::upsert), taking its plain-text
    /// secrets out first (see [`AgentProfile::take_secrets`]). The returned writes put them
    /// into the keyring and delete entries the replaced profile had and this one does not.
    /// No keyring access. Profile ids never change (accounts are keyed by id; a renamed
    /// profile keeps its id), so replacing is the only way an entry goes stale.
    pub fn upsert_secured(
        &mut self,
        mut profile: AgentProfile,
        known_secret_values: &[&str],
    ) -> SecretWrites {
        let mut writes = profile.take_secrets(known_secret_values);
        if let Some(old) = self.find(&profile.id) {
            let keep = profile.secret_refs();
            writes.delete = old
                .secret_refs()
                .into_iter()
                .filter(|location| !keep.contains(location))
                .collect();
        }
        self.upsert(profile);
        writes
    }

    /// Remove a profile like [`remove`](Self::remove); the returned writes delete its keyring
    /// entries (`None` if there was no such profile).
    pub fn remove_secured(&mut self, id: &str) -> Option<SecretWrites> {
        let refs = self.find(id)?.secret_refs();
        self.remove(id);
        Some(SecretWrites {
            delete: refs,
            set: Vec::new(),
        })
    }

    /// Plain-text secrets of all profiles to move into the keyring (startup migration). They
    /// stay in place until [`settle_secret`](Self::settle_secret) sees them confirmed.
    pub fn plaintext_secrets(&self) -> SecretWrites {
        SecretWrites {
            delete: Vec::new(),
            set: self
                .data
                .agents
                .iter()
                .flat_map(|profile| profile.plaintext_secrets(&[]))
                .collect(),
        }
    }

    /// Apply the outcome of a keyring write to the profile it belongs to (see
    /// [`secrets::settle_entry`]); other locations are not handled here.
    pub fn settle_secret(&mut self, result: &WriteResult) -> Option<Settled> {
        let SecretLocation::Agent { profile, kind, key } = &result.location else {
            return None;
        };
        Some(
            match self.data.agents.iter_mut().find(|p| &p.id == profile) {
                Some(p) => p.settle(*kind, key, &result.value, result.stored),
                None if result.stored => Settled::Orphaned,
                None => Settled::Unchanged,
            },
        )
    }

    /// Move plain-text secrets into `store` right away and save `agents.json` without them
    /// (synchronous; the app does this on its secrets worker).
    pub fn migrate_secrets_with(
        &mut self,
        store: &dyn secrets::SecretStore,
    ) -> secrets::SecureOutcome {
        let writes = self.plaintext_secrets();
        let results = secrets::apply_writes(&writes, store);
        let mut changed = false;
        for result in &results {
            changed |= self.settle_secret(result) == Some(Settled::Changed);
        }
        if changed && let Err(err) = self.save() {
            tracing::warn!(
                "Moved secrets into the keyring but could not save `{}`: {err}",
                self.path.display()
            );
        }
        secrets::SecureOutcome::of(&results)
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

    /// Persist the catalog atomically as pretty-printed JSON, creating parent directories if needed.
    /// It replaces what others have written since the last [`refresh`](Self::refresh).
    pub fn save(&mut self) -> anyhow::Result<()> {
        if stamp(&self.path) != self.seen {
            // Keeps a copy of a file that can't be used, such as one with a typo.
            crate::persistence::load_json_or_default::<AgentProfilesFile>(&self.path);
        }
        crate::persistence::write_json_pretty_atomic(&self.path, &self.data)?;
        self.seen = stamp(&self.path);
        Ok(())
    }
}

/// Platform-appropriate config file path (`agents.json`).
pub fn default_config_path() -> PathBuf {
    crate::persistence::config_file_path("agents.json")
}

/// Parse a space-separated argument line with basic single/double quote support.
///
/// A backslash escapes a quote, a backslash or whitespace, and stands for itself before
/// anything else, so `C:\dir\file` needs no quotes.
pub fn parse_args_line(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    // `None` between arguments; an empty quoted argument is `Some("")`.
    let mut current: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match (ch, quote) {
            ('\\', None | Some('"')) => {
                let escaped = chars.next_if(|&c| {
                    matches!(c, '"' | '\\') || (quote.is_none() && (c == '\'' || c.is_whitespace()))
                });
                current.get_or_insert_default().push(escaped.unwrap_or(ch));
            }
            (c, Some(q)) if c == q => quote = None,
            ('\'' | '"', None) => {
                quote = Some(ch);
                current.get_or_insert_default();
            }
            (c, None) if c.is_whitespace() => args.extend(current.take()),
            (c, _) => current.get_or_insert_default().push(c),
        }
    }
    args.extend(current);
    args
}

/// Format an argument list back into a single shell-like input line that [`parse_args_line`]
/// reads as the same arguments.
pub fn format_args_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let needs_quotes = arg.is_empty()
                || arg.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
                || arg.contains(r"\\")
                || arg.ends_with('\\');
            if needs_quotes {
                format!("\"{}\"", arg.replace('\\', r"\\").replace('"', "\\\""))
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
            return Err(format!("Line {} must be `KEY=VALUE`: `{line}`", idx + 1));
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

/// Return `true` when `input` looks like a remote ACP endpoint URL (`ws://`, `wss://`,
/// `http://`, or `https://`) with no internal whitespace.
pub fn is_remote_acp_url(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["ws://", "wss://", "http://", "https://"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return !rest.is_empty() && !rest.starts_with('/');
        }
    }
    false
}

/// Parse newline-delimited HTTP headers (`Header-Name: value` or `Header-Name=value`,
/// ignoring empty lines and `#` comments).
pub fn parse_header_lines(input: &str) -> Result<BTreeMap<String, String>, String> {
    let mut headers = BTreeMap::new();
    for (idx, raw_line) in input.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let split = line.split_once(':').or_else(|| line.split_once('='));
        let Some((key, val)) = split else {
            return Err(format!(
                "Line {} must be `Header-Name: value`: `{line}`",
                idx + 1
            ));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(format!("Line {} has an empty header name", idx + 1));
        }
        headers.insert(key.to_string(), val.trim().to_string());
    }
    Ok(headers)
}

/// Format an HTTP header map into sorted `Header-Name: value` lines for editing.
pub fn format_header_lines(headers: &BTreeMap<String, String>) -> String {
    headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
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

/// Check whether an executable `command` exists either as an explicit path or on `PATH`.
///
/// Designed to run off the UI thread so agent manager cards can display binary availability
/// without blocking rendering.
pub fn is_command_available(command: &Path) -> bool {
    let path_env = std::env::var_os("PATH");
    is_command_available_in(command, path_env.as_deref())
}

/// Deterministic variant of [`is_command_available`] using an explicit `PATH` value (for tests).
pub fn is_command_available_in(command: &Path, path_env: Option<&std::ffi::OsStr>) -> bool {
    if command.as_os_str().is_empty() {
        return false;
    }

    // Explicit relative or absolute path (contains a directory separator).
    if command.is_absolute() || command.components().count() > 1 {
        return executable_with_platform_exts(command).is_some();
    }

    find_in_path(command, path_env).is_some()
}

/// The program `name` in the absolute directories of `path_env`. An empty or relative entry
/// would mean the current directory, which may hold somebody else's files.
pub(super) fn find_in_path(name: &Path, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path_env?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| executable_with_platform_exts(&dir.join(name)))
}

/// `candidate` if it is an executable file; on Windows also with an extension of `PATHEXT`.
fn executable_with_platform_exts(candidate: &Path) -> Option<PathBuf> {
    if is_executable_file(candidate) {
        return Some(candidate.to_path_buf());
    }
    #[cfg(windows)]
    if candidate.extension().is_none() {
        let pathext = std::env::var_os("PATHEXT")
            .unwrap_or_else(|| std::ffi::OsString::from(".EXE;.CMD;.BAT;.COM"));
        for ext in pathext.to_string_lossy().split(';') {
            let ext = ext.trim().trim_start_matches('.');
            let with_ext = candidate.with_extension(ext);
            if !ext.is_empty() && is_executable_file(&with_ext) {
                return Some(with_ext);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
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
        let dir = std::env::temp_dir().join(format!("chatai-profiles-test-{}", std::process::id()));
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
        // Turned off, it stays the default for when it is turned on again.
        mutated.set_disabled(&id2, true);
        assert_eq!(mutated.default_profile().unwrap().id, id1);
        assert_eq!(mutated.enabled().count(), 1);
        assert_eq!(mutated.default_agent_id(), Some(id2.as_str()));
        assert!(mutated.remove(&id2));
        assert_eq!(mutated.default_agent_id(), Some(id1.as_str()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_catalog_that_cannot_be_loaded_survives_the_next_save() {
        let dir =
            std::env::temp_dir().join(format!("chatai-profiles-invalid-{}", std::process::id()));
        let path = dir.join("agents.json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // One source type this version does not know.
        let newer = r#"{"agents": [{"id": "a", "name": "A", "source": {"type": "future"}}]}"#;
        std::fs::write(&path, newer).unwrap();

        let mut store = AgentProfileStore::load_from(path.clone());
        assert!(store.profiles().is_empty());
        store.upsert(AgentProfile::custom(
            "n",
            "N",
            "new-agent",
            vec![],
            BTreeMap::new(),
        ));
        store.save().expect("save agents.json");

        assert!(AgentProfileStore::load_from(path).find("n").is_some());
        let kept = std::fs::read_to_string(dir.join("agents.json.invalid")).unwrap();
        assert_eq!(kept, newer);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_auto_approve_persists_and_adds_the_agents_flag() {
        let mut profile = AgentProfile::registry("claude", "Claude", "claude-acp", BTreeMap::new());
        // Off by default, and omitted from `agents.json` (older files load unchanged).
        assert!(!profile.auto_approve());
        let json = serde_json::to_string(&profile).unwrap();
        assert!(!json.contains("auto_approve"), "{json}");
        assert!(matches!(
            profile.to_launch_target().unwrap(),
            AgentLaunchTarget::Registry { ref extra_args, .. } if extra_args.is_empty()
        ));

        profile.set_auto_approve(true);
        let json = serde_json::to_string(&profile).unwrap();
        let reloaded: AgentProfile = serde_json::from_str(&json).unwrap();
        assert!(reloaded.auto_approve());
        let target = reloaded.to_launch_target().unwrap();
        assert!(matches!(
            &target,
            AgentLaunchTarget::Registry { extra_args, .. }
                if extra_args == &["--dangerously-skip-permissions"]
        ));

        // The resolved command gets the flag appended after the registry's own args.
        let resolved = AgentLaunchTarget::Profile {
            name: "Claude".into(),
            command: PathBuf::from("npx"),
            args: vec!["-y".into(), "@zed-industries/claude-code-acp".into()],
            env: BTreeMap::new(),
        }
        .with_extra_args(vec!["--dangerously-skip-permissions".into()]);
        assert!(matches!(
            resolved,
            AgentLaunchTarget::Profile { ref args, .. }
                if args.last().map(String::as_str) == Some("--dangerously-skip-permissions")
        ));

        // Agents without a known flag launch unchanged even when the switch is on.
        let mut unknown = AgentProfile::registry("oc", "OpenCode", "opencode", BTreeMap::new());
        unknown.set_auto_approve(true);
        assert!(matches!(
            unknown.to_launch_target().unwrap(),
            AgentLaunchTarget::Registry { ref extra_args, .. } if extra_args.is_empty()
        ));

        // Custom profiles have no auto-approve switch.
        let mut custom = AgentProfile::custom("c", "C", "agent", vec![], BTreeMap::new());
        custom.set_auto_approve(true);
        assert!(!custom.auto_approve());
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
        assert_eq!(
            parsed.agents[0].display_command(),
            "registry:openai/codex-acp"
        );
        assert!(matches!(
            parsed.agents[0].to_launch_target().unwrap(),
            AgentLaunchTarget::Registry { registry_id, .. } if registry_id == "openai/codex-acp"
        ));
    }

    #[test]
    fn parses_quoted_args_and_env_lines() {
        let args = parse_args_line(r#"serve-acp --name "my agent" --flag 'a b'"#);
        assert_eq!(
            args,
            vec!["serve-acp", "--name", "my agent", "--flag", "a b"]
        );
        assert_eq!(
            format_args_line(&args),
            r#"serve-acp --name "my agent" --flag "a b""#
        );

        let env = parse_env_lines("# comment\nFOO=bar\nAPI_KEY=abc=123\n\n").unwrap();
        assert_eq!(env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(env.get("API_KEY").map(String::as_str), Some("abc=123"));
        assert!(parse_env_lines("INVALID_LINE").is_err());
    }

    #[test]
    fn detects_command_availability_for_absolute_paths_and_path_env() {
        let dir =
            std::env::temp_dir().join(format!("agentpool-cmd-avail-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let exec_path = dir.join("fake-acp-agent");
        std::fs::write(&exec_path, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&exec_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let non_exec_path = dir.join("not-executable");
        std::fs::write(&non_exec_path, b"plain text").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&non_exec_path, std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }

        assert!(!is_command_available_in(Path::new(""), None));
        assert!(is_command_available_in(&exec_path, None));
        assert!(!is_command_available_in(&dir.join("missing-bin"), None));
        #[cfg(unix)]
        assert!(!is_command_available_in(&non_exec_path, None));

        let path_env = std::env::join_paths([&dir]).unwrap();
        assert!(is_command_available_in(
            Path::new("fake-acp-agent"),
            Some(path_env.as_os_str())
        ));
        assert!(!is_command_available_in(
            Path::new("missing-bin"),
            Some(path_env.as_os_str())
        ));
        assert!(!is_command_available_in(Path::new("fake-acp-agent"), None));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrips_remote_profile_json_and_detects_urls() {
        assert!(is_remote_acp_url("ws://localhost:8765/acp"));
        assert!(is_remote_acp_url("wss://contexter.example/acp"));
        assert!(is_remote_acp_url("http://127.0.0.1:8765"));
        assert!(is_remote_acp_url("HTTPS://agent.example/v2/acp"));
        assert!(!is_remote_acp_url("agentpool serve-acp"));
        assert!(!is_remote_acp_url("ws://localhost:8765 --flag"));
        assert!(!is_remote_acp_url("ftp://example.com"));

        assert!(matches!(
            AgentLaunchTarget::from_quick_input("wss://contexter.example/acp"),
            AgentLaunchTarget::Remote { ref url, bearer_token: None, .. }
                if url == "wss://contexter.example/acp"
        ));
        assert!(matches!(
            AgentLaunchTarget::from_quick_input("agentpool serve-acp"),
            AgentLaunchTarget::CommandLine(ref cmd) if cmd == "agentpool serve-acp"
        ));

        let headers = parse_header_lines("# comment\nX-Workspace: core\nX-Env=staging\n").unwrap();
        assert_eq!(headers.get("X-Workspace").map(String::as_str), Some("core"));
        assert_eq!(headers.get("X-Env").map(String::as_str), Some("staging"));
        assert_eq!(
            format_header_lines(&headers),
            "X-Env: staging\nX-Workspace: core"
        );
        assert!(parse_header_lines("InvalidHeaderLine").is_err());

        let profile = AgentProfile::remote(
            "contexter",
            "Contexter Remote",
            "wss://contexter.example/acp",
            Some("secret-token".to_string()),
            headers.clone(),
        );
        let json = serde_json::to_string(&profile).expect("serialize remote profile");
        assert!(json.contains("\"type\":\"remote\""));
        let decoded: AgentProfile =
            serde_json::from_str(&json).expect("deserialize remote profile");
        assert_eq!(decoded, profile);
        assert_eq!(decoded.display_command(), "wss://contexter.example/acp");
        assert!(matches!(
            decoded.to_launch_target().unwrap(),
            AgentLaunchTarget::Remote {
                name,
                url,
                bearer_token,
                headers: h,
            } if name == "Contexter Remote"
                && url == "wss://contexter.example/acp"
                && bearer_token.as_deref() == Some("secret-token")
                && h == headers
        ));
    }

    /// A keyring that is not there (headless Linux without a Secret Service).
    struct NoKeyring;

    impl secrets::SecretStore for NoKeyring {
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

    fn claude() -> AgentProfile {
        AgentProfile::registry(
            "claude",
            "Claude",
            "claude-acp",
            BTreeMap::from([
                ("ANTHROPIC_API_KEY".to_string(), "sk-ant".to_string()),
                ("LOG_LEVEL".to_string(), "debug".to_string()),
            ]),
        )
    }

    fn remote() -> AgentProfile {
        AgentProfile::remote(
            "contexter",
            "Contexter",
            "wss://contexter.example/acp",
            Some("tok-1".into()),
            BTreeMap::from([
                ("X-Api-Key".to_string(), "hdr-1".to_string()),
                ("X-Workspace".to_string(), "core".to_string()),
            ]),
        )
    }

    /// The `Connect` request for `profile` as the secrets worker hands it on.
    fn connect_resolved(
        profile: &AgentProfile,
        store: &dyn secrets::SecretStore,
    ) -> AgentLaunchTarget {
        let mut req = super::super::AgentRequest::Connect {
            target: profile.to_launch_target().unwrap(),
            cwd: PathBuf::from("/tmp"),
            setup: super::super::SessionSetupOptions {
                secret_refs: profile.secret_refs(),
                ..Default::default()
            },
        };
        secrets::resolve_request(&mut req, |l| store.get(&l.account()).unwrap());
        let super::super::AgentRequest::Connect { target, .. } = req else {
            unreachable!()
        };
        target
    }

    #[test]
    fn profile_env_headers_and_token_live_in_the_keyring_and_resolve_on_connect() {
        let keyring = secrets::MemoryStore::default();
        let dir =
            std::env::temp_dir().join(format!("agentpool-profile-secrets-{}", std::process::id()));
        let path = dir.join("agents.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = AgentProfileStore::load_from(path.clone());
        let mut writes = store.upsert_secured(claude(), &[]);
        writes.extend(store.upsert_secured(remote(), &[]));
        assert!(writes.delete.is_empty());
        // Taken out before any keyring I/O happened.
        store.save().unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        for secret in ["sk-ant", "hdr-1", "tok-1"] {
            assert!(!raw.contains(secret), "{raw}");
        }
        assert!(
            raw.contains("LOG_LEVEL") && raw.contains("X-Workspace"),
            "{raw}"
        );
        assert!(raw.contains("\"bearer_token_in_keyring\": true"), "{raw}");

        let results = secrets::apply_writes(&writes, &keyring);
        assert!(results.iter().all(|r| r.stored));
        for result in &results {
            assert_eq!(store.settle_secret(result), Some(Settled::Unchanged));
        }
        let mut accounts: Vec<_> = keyring.entries().into_keys().collect();
        accounts.sort();
        assert_eq!(
            accounts,
            vec![
                "agent/claude/env/ANTHROPIC_API_KEY",
                "agent/contexter/header/X-Api-Key",
                "agent/contexter/token",
            ]
        );

        let reloaded = AgentProfileStore::load_from(path);
        assert_eq!(
            connect_resolved(reloaded.find("claude").unwrap(), &keyring),
            claude().to_launch_target().unwrap()
        );
        assert_eq!(
            connect_resolved(reloaded.find("contexter").unwrap(), &keyring),
            remote().to_launch_target().unwrap()
        );
        // Without references the target is built as before.
        let plain = AgentProfile::custom("c", "C", "agent", vec![], BTreeMap::new());
        assert!(plain.secret_refs().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plaintext_profile_secrets_migrate_once() {
        let keyring = secrets::MemoryStore::default();
        let dir =
            std::env::temp_dir().join(format!("agentpool-profile-migrate-{}", std::process::id()));
        let path = dir.join("agents.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut legacy = AgentProfileStore::load_from(path.clone());
        legacy.upsert(claude());
        legacy.upsert(remote());
        legacy.save().unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("sk-ant"));

        let mut store = AgentProfileStore::load_from(path.clone());
        assert_eq!(
            store.migrate_secrets_with(&keyring),
            secrets::SecureOutcome {
                moved: 3,
                kept_plaintext: 0
            }
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        for secret in ["sk-ant", "hdr-1", "tok-1"] {
            assert!(!raw.contains(secret), "{raw}");
        }
        let mut again = AgentProfileStore::load_from(path);
        assert_eq!(again.migrate_secrets_with(&keyring), Default::default());
        assert_eq!(
            connect_resolved(again.find("contexter").unwrap(), &keyring),
            remote().to_launch_target().unwrap()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_or_replacing_a_profile_deletes_its_stale_entries() {
        let keyring = secrets::MemoryStore::default();
        let mut store = AgentProfileStore::empty(PathBuf::from("/nonexistent/agents.json"));
        let writes = store.upsert_secured(remote(), &[]);
        secrets::apply_writes(&writes, &keyring);
        assert_eq!(keyring.entries().len(), 2);

        // Same profile, settings changed but secrets kept: nothing is deleted.
        let mut same = store.find("contexter").unwrap().clone();
        same.local_tools = true;
        let writes = store.upsert_secured(same, &[]);
        assert!(writes.is_empty(), "{writes:?}");

        // Replaced without the header (the token is new): the header entry goes.
        let replacement = AgentProfile::remote(
            "contexter",
            "Contexter",
            "wss://contexter.example/acp",
            Some("tok-2".into()),
            BTreeMap::new(),
        );
        let writes = store.upsert_secured(replacement, &[]);
        assert_eq!(writes.delete.len(), 1);
        secrets::apply_writes(&writes, &keyring);
        assert_eq!(
            keyring.entries(),
            std::collections::HashMap::from([(
                "agent/contexter/token".to_string(),
                "tok-2".to_string()
            )])
        );

        assert!(store.remove_secured("missing").is_none());
        let writes = store.remove_secured("contexter").expect("removed");
        secrets::apply_writes(&writes, &keyring);
        assert!(keyring.entries().is_empty());
        assert!(store.profiles().is_empty());
        // A stored value of a removed profile is orphaned.
        let result = WriteResult {
            location: SecretLocation::Agent {
                profile: "contexter".into(),
                kind: SecretKind::Token,
                key: String::new(),
            },
            value: "tok-2".into(),
            stored: true,
        };
        assert_eq!(store.settle_secret(&result), Some(Settled::Orphaned));
    }

    #[test]
    fn editing_a_profile_keeps_masked_keyring_values() {
        let keyring = secrets::MemoryStore::default();
        let mut store = AgentProfileStore::empty(PathBuf::from("/nonexistent/agents.json"));
        secrets::apply_writes(&store.upsert_secured(remote(), &[]), &keyring);
        let old = store.find("contexter").unwrap().clone();

        // The form shows keyring values masked, plain ones as they are.
        assert_eq!(old.masked_bearer_token(), secrets::MASK);
        let shown = old.masked_secret_map();
        assert_eq!(shown["X-Api-Key"], secrets::MASK);
        assert_eq!(shown["X-Workspace"], "core");

        // Renamed and moved, secrets left masked: no keyring writes, still resolvable.
        let mut edited = AgentProfile::remote(
            "contexter",
            "Contexter (prod)",
            "https://contexter.example/api/acp",
            Some(old.masked_bearer_token()),
            shown.clone(),
        );
        edited.keep_masked_secrets(&old).unwrap();
        let writes = store.upsert_secured(edited, &[]);
        assert!(writes.is_empty(), "{writes:?}");
        let saved = store.find("contexter").unwrap();
        assert_eq!(saved.name, "Contexter (prod)");
        assert_eq!(saved.secret_refs(), old.secret_refs());

        // A new token is written; a dropped secret header is deleted.
        let mut edited = AgentProfile::remote(
            "contexter",
            "Contexter",
            "https://contexter.example/api/acp",
            Some("tok-2".into()),
            BTreeMap::from([("X-Workspace".to_string(), "core".to_string())]),
        );
        edited.keep_masked_secrets(saved).unwrap();
        let writes = store.upsert_secured(edited, &[]);
        assert_eq!(writes.set.len(), 1);
        assert_eq!(writes.delete.len(), 1);
        secrets::apply_writes(&writes, &keyring);
        assert_eq!(
            keyring.entries(),
            std::collections::HashMap::from([(
                "agent/contexter/token".to_string(),
                "tok-2".to_string()
            )])
        );

        // A masked value without a keyring entry behind it is refused.
        let saved = store.find("contexter").unwrap().clone();
        let mut edited = saved.clone();
        if let AgentSource::Remote { headers, .. } = &mut edited.source {
            headers.insert("X-Api-Key".into(), secrets::MASK.into());
        }
        assert!(
            edited
                .keep_masked_secrets(&saved)
                .unwrap_err()
                .contains("X-Api-Key")
        );
        let mut as_local = AgentProfile::custom(
            "contexter",
            "Contexter",
            "agent",
            vec![],
            BTreeMap::from([("X-Workspace".to_string(), secrets::MASK.to_string())]),
        );
        assert!(as_local.keep_masked_secrets(&saved).is_err());
    }

    #[test]
    fn without_a_keyring_profile_secrets_stay_in_plain_text() {
        let mut store = AgentProfileStore::empty(PathBuf::from("/nonexistent/agents.json"));
        store.upsert(claude());
        assert_eq!(store.migrate_secrets_with(&NoKeyring).kept_plaintext, 1);
        assert_eq!(store.find("claude"), Some(&claude()));

        // A new profile's values were taken out eagerly; refused, they come back.
        let writes = store.upsert_secured(remote(), &[]);
        assert!(store.find("contexter").unwrap().bearer_token_in_keyring);
        for result in secrets::apply_writes(&writes, &NoKeyring) {
            assert_eq!(store.settle_secret(&result), Some(Settled::Changed));
        }
        assert_eq!(store.find("contexter"), Some(&remote()));
        assert!(store.find("contexter").unwrap().secret_refs().is_empty());
    }

    #[test]
    fn args_line_keeps_every_argument() {
        for args in [
            &["--config", r"C:\Users\me\agent.json"][..],
            &["--filter", r"^\d+$", r"\\server\share", r"C:\dir\"],
            &["--name", "", "-e", "it's", "say \"hi\"", r#"\""#, " a  b "],
        ] {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            assert_eq!(parse_args_line(&format_args_line(&args)), args);
        }
        assert_eq!(
            parse_args_line(r#"C:\my\ dir\x.json "C:\a b\c" it\'s '\d' ''"#),
            [r"C:\my dir\x.json", r"C:\a b\c", "it's", r"\d", ""]
        );
    }

    #[test]
    fn a_file_with_a_typo_changes_nothing_and_is_kept() {
        let dir = std::env::temp_dir().join(format!("agentpool-typo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("agents.json");
        let mut store = AgentProfileStore::empty(path.clone());
        store.upsert(AgentProfile::custom("a", "A", "a", vec![], BTreeMap::new()));
        store.save().unwrap();
        assert!(!store.refresh().unwrap());

        std::fs::write(&path, "{ \"agents\": [,] }").unwrap();
        assert!(store.refresh().is_err());
        assert_eq!(store.profiles().len(), 1);
        store.save().unwrap();
        let kept = std::fs::read_to_string(dir.join("agents.json.invalid")).unwrap();
        assert_eq!(kept, "{ \"agents\": [,] }");
        assert_eq!(AgentProfileStore::load_from(path).profiles().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn who_allows_is_kept_and_a_typo_costs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.json");
        let agent = |id: &str, permissions: &str| {
            let source = serde_json::json!({ "type": "custom", "command": id });
            serde_json::json!({ "id": id, "name": id, "source": source, "permissions": permissions })
        };
        let agents = serde_json::json!({ "agents": [agent("a", "allow"), agent("b", "yolo")] });
        std::fs::write(&path, agents.to_string()).unwrap();
        let mut store = AgentProfileStore::load_from(path.clone());
        store.set_disabled("a", true);
        store.save().unwrap();
        let store = AgentProfileStore::load_from(path);
        let permissions: Vec<_> = store.profiles().iter().map(|p| p.permissions).collect();
        assert_eq!(permissions, [Permissions::Allow, Permissions::Ask]);
    }
}
