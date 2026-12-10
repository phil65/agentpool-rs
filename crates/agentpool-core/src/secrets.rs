//! MCP server secrets in the system keyring instead of `settings.json`.
//!
//! A preset keeps the *names* of its secret env vars (stdio / ACP) or headers (HTTP) in
//! [`McpServerPreset::secret_keys`]; their values live in the platform keyring (macOS Keychain,
//! Windows Credential Manager, Secret Service on Linux/BSD) under service [`SERVICE`] and
//! account `mcp/<preset>/<env|header>/<KEY>`. Values are put back only when the servers are
//! built for `session/*` requests ([`resolve_preset`]), never into `settings.json`.
//!
//! Without a usable keyring (headless Linux without a Secret Service, CI) a value stays in the
//! preset as plain text, as before, and [`plaintext_warning_once`] tells the user once.
//!
//! All functions take a [`SecretStore`]; the process-wide one ([`store`]) is the system keyring,
//! replaced by an in-memory store in tests and `--demo` ([`install_memory_store`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::services::agent::McpServerConfig;
use crate::settings::McpServerPreset;

/// Keyring service name of every entry agentpool-rs writes.
pub const SERVICE: &str = "agentpool-rs";

/// Where secret values are kept: the system keyring or, in tests and demos, memory.
pub trait SecretStore: Send + Sync {
    /// The stored value, `Ok(None)` when there is no entry.
    fn get(&self, account: &str) -> anyhow::Result<Option<String>>;
    fn set(&self, account: &str, value: &str) -> anyhow::Result<()>;
    /// Remove an entry; a missing entry is not an error.
    fn delete(&self, account: &str) -> anyhow::Result<()>;
}

/// The platform keyring (`keyring` crate), service [`SERVICE`].
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringStore;

impl SecretStore for KeyringStore {
    fn get(&self, account: &str) -> anyhow::Result<Option<String>> {
        match keyring::Entry::new(SERVICE, account)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn set(&self, account: &str, value: &str) -> anyhow::Result<()> {
        keyring::Entry::new(SERVICE, account)?.set_password(value)?;
        Ok(())
    }

    fn delete(&self, account: &str) -> anyhow::Result<()> {
        match keyring::Entry::new(SERVICE, account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

/// In-memory store for tests and `--demo` (never touches the system keyring).
#[derive(Debug, Default)]
pub struct MemoryStore {
    entries: Mutex<HashMap<String, String>>,
}

impl MemoryStore {
    /// Snapshot of all entries (for tests).
    pub fn entries(&self) -> HashMap<String, String> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl SecretStore for MemoryStore {
    fn get(&self, account: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account)
            .cloned())
    }

    fn set(&self, account: &str, value: &str) -> anyhow::Result<()> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account.to_string(), value.to_string());
        Ok(())
    }

    fn delete(&self, account: &str) -> anyhow::Result<()> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
        Ok(())
    }
}

static STORE: RwLock<Option<Arc<dyn SecretStore>>> = RwLock::new(None);

/// The process-wide store: the system keyring unless [`set_store`] / [`install_memory_store`]
/// replaced it (in this crate's own tests: always memory).
pub fn store() -> Arc<dyn SecretStore> {
    if let Some(store) = STORE.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return store.clone();
    }
    default_store()
}

#[cfg(not(test))]
fn default_store() -> Arc<dyn SecretStore> {
    Arc::new(KeyringStore)
}

#[cfg(test)]
fn default_store() -> Arc<dyn SecretStore> {
    static MEMORY: std::sync::LazyLock<Arc<MemoryStore>> =
        std::sync::LazyLock::new(Default::default);
    MEMORY.clone()
}

/// Replace the process-wide store.
pub fn set_store(store: Arc<dyn SecretStore>) {
    *STORE.write().unwrap_or_else(|e| e.into_inner()) = Some(store);
}

/// Use an in-memory store from now on, unless a store was installed already (tests, `--demo`).
pub fn install_memory_store() {
    let mut slot = STORE.write().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        *slot = Some(Arc::new(MemoryStore::default()));
    }
}

/// Whether an env var or header name usually holds a credential (`*_KEY`, `*_TOKEN`,
/// `*_SECRET`, `PASSWORD`, `Authorization`, connection strings, …).
///
/// Names are split into words at `_`, `-`, `.` and camelCase boundaries, so
/// `TOKENIZERS_PARALLELISM` or `MAX_TOKENS` do not match while `accessToken` does.
pub fn looks_secret(name: &str) -> bool {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if matches!(c, '_' | '-' | '.' | ' ') {
            words.push(std::mem::take(&mut current));
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower {
            words.push(std::mem::take(&mut current));
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        current.extend(c.to_uppercase());
    }
    words.push(current);
    words.retain(|w| !w.is_empty());

    // Whole words (`PGPASSWORD`, `BEARERTOKEN` match by their ending).
    const SECRET_WORDS: &[&str] = &[
        "SECRETS",
        "PWD",
        "PASSPHRASE",
        "CREDENTIAL",
        "CREDENTIALS",
        "AUTHORIZATION",
        "COOKIE",
        "DSN",
        "PAT",
    ];
    const SECRET_ENDINGS: &[&str] = &["SECRET", "PASSWORD", "PASSWD", "TOKEN", "APIKEY"];
    const SECRET_PAIRS: &[(&str, &str)] = &[
        ("API", "KEY"),
        ("PRIVATE", "KEY"),
        ("CONNECTION", "STRING"),
        ("DATABASE", "URL"),
        ("DB", "URL"),
    ];
    words.iter().any(|w| {
        SECRET_WORDS.contains(&w.as_str()) || SECRET_ENDINGS.iter().any(|end| w.ends_with(end))
    }) || words.last().is_some_and(|w| w == "KEY")
        || words
            .windows(2)
            .any(|pair| SECRET_PAIRS.contains(&(pair[0].as_str(), pair[1].as_str())))
}

/// The env vars (stdio / ACP) or headers (HTTP) of a server, and their account kind.
fn secret_map(
    server: &McpServerConfig,
) -> (&'static str, &std::collections::BTreeMap<String, String>) {
    match server {
        McpServerConfig::Stdio { env, .. } | McpServerConfig::Acp { env, .. } => ("env", env),
        McpServerConfig::Http { headers, .. } => ("header", headers),
    }
}

fn secret_map_mut(server: &mut McpServerConfig) -> &mut std::collections::BTreeMap<String, String> {
    match server {
        McpServerConfig::Stdio { env, .. } | McpServerConfig::Acp { env, .. } => env,
        McpServerConfig::Http { headers, .. } => headers,
    }
}

/// Keyring account of one secret: `mcp/<preset>/<env|header>/<KEY>`.
pub fn account(preset_name: &str, server: &McpServerConfig, key: &str) -> String {
    let (kind, _) = secret_map(server);
    format!("mcp/{preset_name}/{kind}/{key}")
}

/// Env vars / headers of `server` to keep out of `settings.json`: names that [`looks_secret`],
/// and values that contain one of `known_secret_values` (e.g. registry inputs marked
/// `isSecret`, also when a header template wraps them, as in `Bearer {token}`).
pub fn secret_candidates(server: &McpServerConfig, known_secret_values: &[&str]) -> Vec<String> {
    let (_, map) = secret_map(server);
    map.iter()
        .filter(|(key, value)| {
            !value.is_empty()
                && (looks_secret(key)
                    || known_secret_values
                        .iter()
                        .any(|secret| !secret.is_empty() && value.contains(secret)))
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Result of moving values into the keyring.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SecureOutcome {
    /// Values now in the keyring (and gone from the preset).
    pub moved: usize,
    /// Values kept in plain text because the keyring did not take them.
    pub kept_plaintext: usize,
}

impl SecureOutcome {
    pub fn add(&mut self, other: SecureOutcome) {
        self.moved += other.moved;
        self.kept_plaintext += other.kept_plaintext;
    }
}

static PLAINTEXT_WARNED: AtomicBool = AtomicBool::new(false);

/// The warning to show when values had to stay in plain text: once per process.
pub fn plaintext_warning_once(outcome: &SecureOutcome) -> Option<String> {
    (outcome.kept_plaintext > 0 && !PLAINTEXT_WARNED.swap(true, Ordering::SeqCst)).then(|| {
        "No system keyring available: MCP server secrets are stored in plain text in settings.json"
            .to_string()
    })
}

/// Move the values of `keys` from the preset's env / headers into `store`, recording them in
/// `secret_keys`. A value the store does not take (or does not give back unchanged) stays in
/// plain text.
pub fn secure_preset(
    preset: &mut McpServerPreset,
    keys: &[String],
    store: &dyn SecretStore,
) -> SecureOutcome {
    let mut outcome = SecureOutcome::default();
    let name = preset.name().to_string();
    for key in keys {
        let Some(value) = secret_map(&preset.server).1.get(key).cloned() else {
            continue;
        };
        let account = account(&name, &preset.server, key);
        // Read back: a backend that accepts but does not keep values (e.g. `keyring`'s mock
        // fallback on unsupported platforms) must not make us drop the plain-text copy.
        let stored = store
            .set(&account, &value)
            .and_then(|()| store.get(&account))
            .map(|got| got.as_deref() == Some(value.as_str()));
        match stored {
            Ok(true) => {
                secret_map_mut(&mut preset.server).remove(key);
                if !preset.secret_keys.contains(key) {
                    preset.secret_keys.push(key.clone());
                }
                outcome.moved += 1;
            }
            Ok(false) => {
                tracing::warn!("Keyring did not keep `{account}`; leaving it in settings.json");
                outcome.kept_plaintext += 1;
            }
            Err(err) => {
                tracing::warn!(
                    "Keyring unavailable for `{account}`: {err}; leaving it in settings.json"
                );
                outcome.kept_plaintext += 1;
            }
        }
    }
    outcome
}

/// The preset's server with its keyring values filled back in (for `session/*` requests).
/// A missing or unreadable value is logged and left out.
pub fn resolve_preset(preset: &McpServerPreset, store: &dyn SecretStore) -> McpServerConfig {
    let mut server = preset.server.clone();
    for key in &preset.secret_keys {
        let account = account(preset.name(), &preset.server, key);
        match store.get(&account) {
            Ok(Some(value)) => {
                secret_map_mut(&mut server).insert(key.clone(), value);
            }
            Ok(None) => tracing::warn!("MCP secret `{account}` is missing from the keyring"),
            Err(err) => tracing::warn!("Could not read MCP secret `{account}`: {err}"),
        }
    }
    server
}

/// Delete the preset's keyring entries (when it is removed or replaced).
pub fn delete_preset_secrets(preset: &McpServerPreset, store: &dyn SecretStore) {
    for key in &preset.secret_keys {
        let account = account(preset.name(), &preset.server, key);
        if let Err(err) = store.delete(&account) {
            tracing::warn!("Could not delete MCP secret `{account}`: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;

    /// A keyring that is not there (headless Linux without a Secret Service).
    struct UnavailableStore;

    impl SecretStore for UnavailableStore {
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

    fn stdio(name: &str, env: &[(&str, &str)]) -> McpServerPreset {
        McpServerPreset::enabled(McpServerConfig::Stdio {
            name: name.into(),
            command: PathBuf::from("npx"),
            args: vec!["server".into()],
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        })
    }

    #[test]
    fn secret_name_heuristic() {
        for name in [
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "GITHUB_PERSONAL_ACCESS_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "CLIENT_SECRET",
            "PASSWORD",
            "DB_PASSWORD",
            "PGPASSWORD",
            "Authorization",
            "Proxy-Authorization",
            "X-API-Key",
            "x-auth-token",
            "apiKey",
            "accessToken",
            "DATABASE_URL",
            "SENTRY_DSN",
            "MONGO_CONNECTION_STRING",
            "GITLAB_PAT",
            "Cookie",
        ] {
            assert!(looks_secret(name), "{name} should look secret");
        }
        for name in [
            "PATH",
            "HOME",
            "NODE_ENV",
            "LOG_LEVEL",
            "MAX_TOKENS",
            "TOKENIZERS_PARALLELISM",
            "KEY_FILE",
            "AWS_ACCESS_KEY_ID",
            "Content-Type",
            "Accept",
            "ALLOWED_DIRECTORIES",
            "",
        ] {
            assert!(!looks_secret(name), "{name} should not look secret");
        }
    }

    #[test]
    fn candidates_use_names_and_known_secret_values() {
        let http = McpServerConfig::Http {
            name: "search".into(),
            url: "https://example.com/mcp".into(),
            headers: BTreeMap::from([
                ("X-Custom".to_string(), "Bearer s3cr3t".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
                ("X-Api-Key".to_string(), String::new()),
            ]),
        };
        assert!(secret_candidates(&http, &[]).is_empty());
        assert_eq!(secret_candidates(&http, &["s3cr3t", ""]), vec!["X-Custom"]);
    }

    #[test]
    fn secure_moves_values_into_the_store_and_resolve_puts_them_back() {
        let store = MemoryStore::default();
        let mut preset = stdio("gh", &[("GITHUB_TOKEN", "ghp_x"), ("LOG_LEVEL", "debug")]);
        let keys = secret_candidates(&preset.server, &[]);
        let outcome = secure_preset(&mut preset, &keys, &store);
        assert_eq!(
            outcome,
            SecureOutcome {
                moved: 1,
                kept_plaintext: 0
            }
        );
        assert_eq!(preset.secret_keys, vec!["GITHUB_TOKEN"]);
        let McpServerConfig::Stdio { env, .. } = &preset.server else {
            unreachable!()
        };
        assert_eq!(env.keys().collect::<Vec<_>>(), vec!["LOG_LEVEL"]);
        assert_eq!(
            store
                .entries()
                .get("mcp/gh/env/GITHUB_TOKEN")
                .map(String::as_str),
            Some("ghp_x")
        );

        let McpServerConfig::Stdio { env, .. } = resolve_preset(&preset, &store) else {
            unreachable!()
        };
        assert_eq!(env.get("GITHUB_TOKEN").map(String::as_str), Some("ghp_x"));
        assert_eq!(env.get("LOG_LEVEL").map(String::as_str), Some("debug"));

        delete_preset_secrets(&preset, &store);
        assert!(store.entries().is_empty());
    }

    #[test]
    fn headers_use_the_header_account_kind() {
        let store = MemoryStore::default();
        let mut preset = McpServerPreset::enabled(McpServerConfig::Http {
            name: "search".into(),
            url: "https://example.com/mcp".into(),
            headers: BTreeMap::from([("Authorization".to_string(), "Bearer abc".to_string())]),
        });
        let keys = secret_candidates(&preset.server, &[]);
        secure_preset(&mut preset, &keys, &store);
        assert_eq!(
            store
                .entries()
                .get("mcp/search/header/Authorization")
                .map(String::as_str),
            Some("Bearer abc")
        );
    }

    #[test]
    fn unavailable_store_keeps_values_in_plain_text() {
        let mut preset = stdio("gh", &[("GITHUB_TOKEN", "ghp_x")]);
        let before = preset.clone();
        let keys = secret_candidates(&preset.server, &[]);
        let outcome = secure_preset(&mut preset, &keys, &UnavailableStore);
        assert_eq!(
            outcome,
            SecureOutcome {
                moved: 0,
                kept_plaintext: 1
            }
        );
        assert_eq!(preset, before);
        assert_eq!(resolve_preset(&preset, &UnavailableStore), before.server);
        delete_preset_secrets(&preset, &UnavailableStore);

        let first = plaintext_warning_once(&outcome);
        assert!(first.is_some_and(|w| w.contains("plain text")));
        assert_eq!(plaintext_warning_once(&outcome), None);
    }

    #[test]
    fn a_store_that_forgets_values_keeps_plain_text() {
        /// Accepts writes but never returns them (like `keyring`'s mock fallback).
        struct Forgetful;
        impl SecretStore for Forgetful {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Ok(None)
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let mut preset = stdio("gh", &[("GITHUB_TOKEN", "ghp_x")]);
        let keys = secret_candidates(&preset.server, &[]);
        let outcome = secure_preset(&mut preset, &keys, &Forgetful);
        assert_eq!(outcome.kept_plaintext, 1);
        assert!(preset.secret_keys.is_empty());
    }
}
