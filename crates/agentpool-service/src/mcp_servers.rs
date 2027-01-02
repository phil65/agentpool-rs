//! Named servers for sessions and scripts. Only our list is writable. The app owns settings.json and
//! both lists use the same keyring accounts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agentpool_core::persistence::write_json_pretty_atomic;
use agentpool_core::secrets::{self, SecretLocation, SecretWrites};
use agentpool_core::services::agent::{
    McpServerConfig, SessionCapabilitiesInfo, SessionSetupOptions,
};
use agentpool_core::settings::McpServerPreset;
use anyhow::{Context as _, Result, bail};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use serde::Deserialize;
use serde_json::{Value, json};

pub const LIST: &str = "mcp_servers";
pub const SET: &str = "set_mcp_server";
const FILE: &str = "mcp_servers.json";
const APP: &str = "settings.json";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct List {
    /// Start this named server, list its tools and stop it. Without this, list server configs.
    tools: Option<String>,
    /// With `tools`, give one tool's full description and input schema.
    tool: Option<String>,
    /// For more tools, pass back the previous page's `next`.
    offset: Option<usize>,
    /// Absolute working folder for the lookup. Defaults to your current folder.
    cwd: Option<PathBuf>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Set {
    /// The name to give to `ask_agent`.
    name: String,
    /// For stdio, the program the agent starts.
    command: Option<PathBuf>,
    /// For stdio, arguments to the program.
    args: Option<Vec<String>>,
    /// For stdio, environment variables without secrets.
    env: Option<BTreeMap<String, String>>,
    /// For HTTP, the server URL.
    url: Option<String>,
    /// For HTTP, request headers without secrets.
    headers: Option<BTreeMap<String, String>>,
    /// Names of environment variables or headers the user sets in the keyring.
    #[serde(default)]
    secrets: Vec<String>,
    /// With just the name, remove this server from our list. Keep the app's entry and keys.
    #[serde(default)]
    remove: bool,
}

pub fn tools() -> [Tool; 2] {
    [
        Tool::new(LIST,
            "List named servers for `ask_agent` and scripts. Give `tools` to start one and list its tools. \
             Give `tool` too for one schema. Without arguments, shows their settings and \
             where they come from. Our list wins over the app's for the same name. `secrets` lists \
             keyring names only. Tell the user which `missing` keys to set. Never put API keys or \
             tokens in a config.",
            schema_for_type::<List>())
            .with_annotations(ToolAnnotations::new().read_only(false)),
        Tool::new(SET,
            "Save or remove a named MCP server for `ask_agent` and scripts. Give the full config each time. \
             For stdio give `command`, with optional `args` and `env`. For HTTP give `url` and optional \
             `headers`. Never put API keys or tokens in the config. Give their names in `secrets` \
             and tell the user which keys to set in the keyring. A value under a secret name goes \
             to the shared keyring. Only our list changes.",
            schema_for_type::<Set>())
            .with_annotations(ToolAnnotations::new().read_only(false).destructive(true)),
    ]
}

fn read<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(e).with_context(|| format!("Cannot read {}", path.display())),
    };
    // A parse error can quote a value from a config file.
    serde_json::from_slice(&bytes).map_err(|e| {
        anyhow::anyhow!(
            "Cannot read {} at line {}, column {}.",
            path.display(),
            e.line(),
            e.column()
        )
    })
}

#[derive(Default, Deserialize)]
struct App {
    #[serde(default)]
    mcp_server_presets: Vec<McpServerPreset>,
}

fn presets(profiles: &Path) -> Result<Vec<(&'static str, McpServerPreset)>> {
    let ours: Vec<McpServerPreset> = read(&profiles.with_file_name(FILE))?;
    let app: App = read(&profiles.with_file_name(APP))?;
    let ours = ours.into_iter().map(|p| (FILE, p));
    let theirs = app.mcp_server_presets.into_iter().map(|p| (APP, p));
    Ok(ours.chain(theirs).collect())
}

/// Only show public settings, even for an older app file with secrets still in it.
fn describe(source: &str, mut preset: McpServerPreset) -> Value {
    let store = secrets::store();
    let missing: Vec<_> = preset
        .secret_keys
        .iter()
        .filter(|key| {
            let account = SecretLocation::mcp(&preset.server, key).account();
            !matches!(store.get(&account), Ok(Some(value)) if !value.is_empty())
        })
        .collect();
    secrets::secret_map_mut(&mut preset.server)
        .retain(|key, _| !secrets::looks_secret(key) && !preset.secret_keys.contains(key));
    let mut info = match &preset.server {
        McpServerConfig::Http { url, headers, .. } => {
            json!({"transport":"http","url":url,"headers":headers})
        }
        McpServerConfig::Stdio {
            command, args, env, ..
        }
        | McpServerConfig::Acp {
            command, args, env, ..
        } => {
            let transport = if matches!(preset.server, McpServerConfig::Acp { .. }) {
                "acp"
            } else {
                "stdio"
            };
            json!({"transport":transport,"command":command,"args":args,"env":env})
        }
    };
    info["name"] = json!(preset.name());
    info["source"] = json!(source);
    info["secrets"] = json!(preset.secret_keys);
    info["missing"] = json!(missing);
    info
}

pub async fn list(profiles: PathBuf, request: List, cwd: Option<&Path>) -> Result<String> {
    if let Some(name) = request.tools {
        let cwd = request.cwd.or_else(|| cwd.map(Path::to_owned));
        return crate::mcp_client::lookup(profiles, name, cwd, request.tool, request.offset).await;
    }
    if request.tool.is_some() || request.offset.is_some() || request.cwd.is_some() {
        bail!("Give the server name in `tools` or leave out `tool`, `offset` and `cwd`.");
    }
    tokio::task::spawn_blocking(move || {
        let mut names = BTreeSet::new();
        let mut servers = Vec::new();
        for (source, preset) in presets(&profiles)? {
            let first = names.insert(preset.name().to_owned());
            let mut info = describe(source, preset);
            if !first {
                info["shadowed"] = json!(true);
            }
            servers.push(info);
        }
        Ok(json!({"servers":servers}).to_string())
    })
    .await?
}

pub async fn set(profiles: PathBuf, request: Set) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        // Serialize read-modify-write across clients of the same server.
        static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = WRITING.lock().expect("MCP server list");
        request.save(&profiles.with_file_name(FILE))
    })
    .await?
}

impl Set {
    fn save(self, path: &Path) -> Result<String> {
        let Self {
            name,
            command,
            args,
            env,
            url,
            headers,
            secrets,
            remove,
        } = self;
        if name.trim().is_empty() || name.trim() != name {
            bail!("Give the server a name without leading or trailing spaces.");
        }
        if path.is_symlink() {
            bail!("Won't write through a symlink at {}.", path.display());
        }
        let mut ours: Vec<McpServerPreset> = read(path)?;
        let before = ours.len();
        ours.retain(|p| p.name() != name);
        if remove {
            if command.is_some()
                || args.is_some()
                || env.is_some()
                || url.is_some()
                || headers.is_some()
                || !secrets.is_empty()
            {
                bail!("To remove a server give just `name` and `remove: true`.");
            }
            if before == ours.len() {
                bail!("No server `{name}` in {FILE}. Only the app can remove one from {APP}.");
            }
            // The app may still need the same accounts.
            write_json_pretty_atomic(path, &ours)?;
            return Ok(json!({"removed":name}).to_string());
        }
        let mut server = match (command, url) {
            (Some(command), None) if headers.is_none() && !command.as_os_str().is_empty() => {
                McpServerConfig::Stdio {
                    name,
                    command,
                    args: args.unwrap_or_default(),
                    env: env.unwrap_or_default(),
                }
            }
            (None, Some(url)) if args.is_none() && env.is_none() && !url.trim().is_empty() => {
                McpServerConfig::Http {
                    name,
                    url,
                    headers: headers.unwrap_or_default(),
                }
            }
            _ => bail!(
                "Give either `command` with optional `args` and `env`, or `url` with optional `headers`."
            ),
        };
        let mut keys: BTreeSet<_> = secrets.into_iter().collect();
        // Also treat an empty value under a secret name as a request for the user's key.
        keys.extend(
            secrets::secret_map(&server)
                .keys()
                .filter(|key| secrets::looks_secret(key))
                .cloned(),
        );
        let mut writes = SecretWrites::default();
        for key in &keys {
            if key.trim().is_empty() {
                bail!("Give a key name in `secrets`.");
            }
            if let Some(value) = secrets::secret_map_mut(&mut server).remove(key)
                && !value.is_empty()
            {
                writes.set.push((SecretLocation::mcp(&server, key), value));
            }
        }
        // Never fall back to writing a refused key in plain text.
        for result in secrets::apply_writes(&writes, secrets::store().as_ref()) {
            if !result.stored {
                bail!(
                    "The keyring could not keep `{}`. Ask the user to set it. No config was saved.",
                    result.location.account()
                );
            }
        }
        let mut preset = McpServerPreset::enabled(server);
        preset.secret_keys = keys.into_iter().collect();
        ours.push(preset.clone());
        write_json_pretty_atomic(path, &ours)?;
        Ok(describe(FILE, preset).to_string())
    }
}

fn find<'a>(all: &'a [(&str, McpServerPreset)], name: &str) -> Result<&'a McpServerPreset> {
    all.iter()
        .find(|(_, p)| p.name() == name)
        .map(|(_, p)| p)
        .with_context(|| {
            format!(
                "Unknown MCP server `{name}`. See `mcp_servers` or add it with `set_mcp_server`."
            )
        })
}

/// Resolve the same preset and keyring accounts as a session, just before connecting.
pub fn for_script(profiles: &Path, name: &str) -> Result<McpServerConfig> {
    let all = presets(profiles)?;
    let preset = find(&all, name)?;
    let mut server = preset.server.clone();
    if matches!(server, McpServerConfig::Acp { .. }) {
        bail!(
            "MCP server `{name}` needs an ACP agent. Use `ask_agent` or choose a stdio or HTTP server."
        );
    }
    let store = secrets::store();
    for key in &preset.secret_keys {
        let account = SecretLocation::mcp(&server, key).account();
        let value = store
            .get(&account)
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
            .with_context(|| {
                format!("MCP server `{name}` needs `{key}`. Ask the user to set it in the keyring.")
            })?;
        crate::mask::remember(&value);
        secrets::secret_map_mut(&mut server).insert(key.clone(), value);
    }
    Ok(server)
}

/// Look up the names again on each open, including after an idle agent restarts.
/// Only the request about to go out gets the actual keyring values.
pub fn attach(
    profiles: &Path,
    names: &[String],
    agent: &str,
    remote: bool,
    caps: &SessionCapabilitiesInfo,
    setup: &mut SessionSetupOptions,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let all = presets(profiles)?;
    for name in names {
        if setup.mcp_servers.iter().any(|s| s.name() == name) {
            bail!(
                "MCP server `{name}` is already in this session setup. Give each name only once, including the answer server for a `schema`."
            );
        }
        let preset = find(&all, name)?;
        let (kind, supported) = match &preset.server {
            McpServerConfig::Stdio { .. } if remote => bail!(
                "Remote agent {agent} can't start stdio MCP server `{name}`. See `mcp_servers` in `agent_info`."
            ),
            McpServerConfig::Stdio { .. } => ("stdio", caps.can_mcp_stdio),
            McpServerConfig::Http { .. } => ("HTTP", caps.can_mcp_http),
            McpServerConfig::Acp { .. } => ("ACP", caps.can_mcp_acp),
        };
        if !supported {
            bail!(
                "{agent} can't use {kind} MCP server `{name}`. See `mcp_servers` in `agent_info`."
            );
        }
        setup.secret_refs.extend(
            preset
                .secret_keys
                .iter()
                .map(|key| SecretLocation::mcp(&preset.server, key)),
        );
        setup.mcp_servers.push(preset.server.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_setup_refuses_stdio_for_a_remote_agent_even_if_advertised() {
        let folder = tempfile::tempdir().unwrap();
        let server = McpServerConfig::Stdio {
            name: "local".into(),
            command: "program".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
        };
        write_json_pretty_atomic(
            &folder.path().join(FILE),
            &[McpServerPreset::enabled(server)],
        )
        .unwrap();
        let caps = SessionCapabilitiesInfo {
            can_mcp_stdio: true,
            ..Default::default()
        };
        let error = attach(
            &folder.path().join("agents.json"),
            &["local".into()],
            "Away",
            true,
            &caps,
            &mut SessionSetupOptions::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("local") && error.contains("Remote") && error.contains("agent_info"),
            "{error}"
        );
    }
}
