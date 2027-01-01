//! Secrets in the system keyring instead of `settings.json` / `agents.json`.
//!
//! # What is kept where
//!
//! Secret values live in the platform keyring (macOS Keychain, Windows Credential Manager,
//! Secret Service on Linux/BSD) under service [`SERVICE`]; the JSON files keep only references.
//! Each value has a [`SecretLocation`], whose [`account`](SecretLocation::account) is:
//!
//! | Secret | Reference in the file | Account |
//! | --- | --- | --- |
//! | MCP preset env var (stdio / ACP) or header (HTTP) | `McpServerPreset::secret_keys` | `mcp/<preset>/<env\|header>/<KEY>` |
//! | Agent profile env var (custom / registry) or header (remote) | `AgentProfile::secret_keys` | `agent/<profile id>/<env\|header>/<KEY>` |
//! | Remote agent bearer token | `AgentProfile::bearer_token_in_keyring` | `agent/<profile id>/token` |
//! | Speech-to-text API key | `SpeechSettings::api_key_in_keyring` | `speech/api_key` |
//!
//! Secrets are: names that [`looks_secret`], values the caller knows to be secret (registry
//! inputs marked `isSecret`), remote bearer tokens and the speech API key.
//!
//! Without a usable keyring (headless Linux without a Secret Service, CI) a value stays in the
//! file as plain text, as before, and [`plaintext_warning_once`] tells the user once.
//!
//! # Threading
//!
//! Keyring calls can block for a long time (a locked Secret Service collection shows an
//! unlock prompt), so the UI never calls a [`SecretStore`] itself:
//!
//! - **Writes** (adding / removing a preset or profile, a new speech key, the startup
//!   migration) are planned on the UI thread as [`SecretWrites`] without any I/O and executed
//!   by the [`SecretsWorker`], one dedicated thread working through a FIFO queue. Its
//!   [`WriteResult`]s go back to the UI, which settles them into the files
//!   (`settle_secret` of `AppSettings` / `AgentProfileStore`).
//! - **New values** are taken out of the in-memory settings right away ("eager"), so the
//!   plain text never reaches the disk while the keyring is busy; when the keyring then
//!   refuses one, settling puts it back as plain text. **Migrated values** stay in place
//!   until the keyring has confirmed them, so an interrupted migration loses nothing.
//! - **Reads**: requests carry references ([`crate::services::agent::SessionSetupOptions::secret_refs`]) and are
//!   filled in by [`SecretsWorker::resolve_request`] after the UI has sent them and before
//!   they reach the ACP worker; the speech key is filled in the same way right before a
//!   transcription ([`SecretsWorker::resolve_speech`]).
//! - **Order**: writes, deletions and reads share the worker's queue. A request sent after a
//!   write was planned is resolved after that write, and a value the keyring refused is
//!   still served from the worker's memory until the UI has put it back in plain text.
//!
//! Without a worker (tests, `--demo`) the frontend runs the same plans synchronously against
//! [`store`], an in-memory store there ([`install_memory_store`]). The functions taking a
//! `&dyn SecretStore` are those synchronous building blocks.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::services::agent::{AgentLaunchTarget, AgentRequest, McpServerConfig};
use crate::settings::{McpServerPreset, SpeechSettings};

/// Keyring service name of every entry agentpool-rs writes.
pub const SERVICE: &str = "agentpool-rs";

/// Shown in an edit field in place of a value that lives in the keyring; saving the field
/// unchanged keeps the stored value.
pub const MASK: &str = "••••••••";

/// Where secret values are kept: the system keyring or, in tests and demos, memory.
pub trait SecretStore: Send + Sync {
    /// The stored value, `Ok(None)` when there is no entry.
    fn get(&self, account: &str) -> anyhow::Result<Option<String>>;
    fn set(&self, account: &str, value: &str) -> anyhow::Result<()>;
    /// Remove an entry; a missing entry is not an error.
    fn delete(&self, account: &str) -> anyhow::Result<()>;
}

/// The platform keyring (`keyring` crate), service [`SERVICE`].
#[cfg(feature = "keyring")]
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringStore;

#[cfg(feature = "keyring")]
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

#[cfg(all(not(test), feature = "keyring"))]
fn default_store() -> Arc<dyn SecretStore> {
    Arc::new(KeyringStore)
}

#[cfg(any(test, not(feature = "keyring")))]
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

// ---------------------------------------------------------------------------------------------
// Locations and accounts
// ---------------------------------------------------------------------------------------------

/// What a secret fills in: an env var, a header or a remote agent's bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretKind {
    Env,
    Header,
    Token,
}

impl SecretKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Header => "header",
            Self::Token => "token",
        }
    }
}

/// Where one secret value belongs (and so its keyring [`account`](Self::account)).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SecretLocation {
    /// Env var (stdio / ACP) or header (HTTP) `key` of the MCP server preset `preset`.
    Mcp {
        preset: String,
        kind: SecretKind,
        key: String,
    },
    /// Env var (custom / registry) or header (remote) `key` of the agent profile `profile`,
    /// or with [`SecretKind::Token`] its bearer token (`key` empty).
    Agent {
        profile: String,
        kind: SecretKind,
        key: String,
    },
    /// `speech.api_key` in `settings.json`.
    SpeechApiKey,
}

impl SecretLocation {
    /// The keyring account (see the table in the module docs).
    pub fn account(&self) -> String {
        match self {
            Self::Mcp { preset, kind, key } => format!("mcp/{preset}/{}/{key}", kind.as_str()),
            Self::Agent {
                profile,
                kind: SecretKind::Token,
                ..
            } => format!("agent/{profile}/token"),
            Self::Agent { profile, kind, key } => {
                format!("agent/{profile}/{}/{key}", kind.as_str())
            }
            Self::SpeechApiKey => "speech/api_key".to_string(),
        }
    }

    /// Location of the env var / header `key` of an MCP server preset.
    pub fn mcp(server: &McpServerConfig, key: &str) -> Self {
        Self::Mcp {
            preset: server.name().to_string(),
            kind: mcp_kind(server),
            key: key.to_string(),
        }
    }
}

/// Env vars (stdio / ACP) or headers (HTTP) of a server.
pub fn mcp_kind(server: &McpServerConfig) -> SecretKind {
    match server {
        McpServerConfig::Stdio { .. } | McpServerConfig::Acp { .. } => SecretKind::Env,
        McpServerConfig::Http { .. } => SecretKind::Header,
    }
}

/// The env vars (stdio / ACP) or headers (HTTP) of a server.
pub fn secret_map(server: &McpServerConfig) -> &BTreeMap<String, String> {
    match server {
        McpServerConfig::Stdio { env, .. } | McpServerConfig::Acp { env, .. } => env,
        McpServerConfig::Http { headers, .. } => headers,
    }
}

/// The env vars (stdio / ACP) or headers (HTTP) of a server, for filling secrets in or out.
pub fn secret_map_mut(server: &mut McpServerConfig) -> &mut BTreeMap<String, String> {
    match server {
        McpServerConfig::Stdio { env, .. } | McpServerConfig::Acp { env, .. } => env,
        McpServerConfig::Http { headers, .. } => headers,
    }
}

/// Keyring account of one MCP secret: `mcp/<preset>/<env|header>/<KEY>`.
pub fn account(preset_name: &str, server: &McpServerConfig, key: &str) -> String {
    SecretLocation::Mcp {
        preset: preset_name.to_string(),
        kind: mcp_kind(server),
        key: key.to_string(),
    }
    .account()
}

/// Entries of `map` to keep out of the files: non-empty values whose names [`looks_secret`]
/// or that contain one of `known_secret_values` (e.g. registry inputs marked `isSecret`, also
/// when a header template wraps them, as in `Bearer {token}`).
pub fn secret_entries(map: &BTreeMap<String, String>, known_secret_values: &[&str]) -> Vec<String> {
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

/// [`secret_entries`] of a server's env vars (stdio / ACP) or headers (HTTP).
pub fn secret_candidates(server: &McpServerConfig, known_secret_values: &[&str]) -> Vec<String> {
    secret_entries(secret_map(server), known_secret_values)
}

// ---------------------------------------------------------------------------------------------
// Writes and settling
// ---------------------------------------------------------------------------------------------

/// Keyring changes planned on the UI thread: deletions first, then writes.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretWrites {
    pub delete: Vec<SecretLocation>,
    pub set: Vec<(SecretLocation, String)>,
}

impl SecretWrites {
    pub fn is_empty(&self) -> bool {
        self.delete.is_empty() && self.set.is_empty()
    }

    pub fn extend(&mut self, other: SecretWrites) {
        self.delete.extend(other.delete);
        self.set.extend(other.set);
    }
}

impl std::fmt::Debug for SecretWrites {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretWrites")
            .field("delete", &self.delete)
            .field(
                "set",
                &self.set.iter().map(|(loc, _)| loc).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// What happened to one value of [`SecretWrites::set`].
#[derive(Clone, PartialEq, Eq)]
pub struct WriteResult {
    pub location: SecretLocation,
    pub value: String,
    /// The keyring took the value and gives it back unchanged.
    pub stored: bool,
}

impl std::fmt::Debug for WriteResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteResult")
            .field("location", &self.location)
            .field("stored", &self.stored)
            .finish_non_exhaustive()
    }
}

/// Write `value` and read it back: a backend that accepts but does not keep values (e.g.
/// `keyring`'s mock fallback on unsupported platforms) must not make us drop the plain text.
fn store_verified(store: &dyn SecretStore, account: &str, value: &str) -> bool {
    match store
        .set(account, value)
        .and_then(|()| store.get(account))
        .map(|got| got.as_deref() == Some(value))
    {
        Ok(true) => true,
        Ok(false) => {
            tracing::warn!("Keyring did not keep `{account}`; keeping it in plain text");
            false
        }
        Err(err) => {
            tracing::warn!("Keyring unavailable for `{account}`: {err}; keeping it in plain text");
            false
        }
    }
}

/// Run planned writes against `store` (deletions first). A failed deletion is logged.
pub fn apply_writes(writes: &SecretWrites, store: &dyn SecretStore) -> Vec<WriteResult> {
    for location in &writes.delete {
        let account = location.account();
        if let Err(err) = store.delete(&account) {
            tracing::warn!("Could not delete secret `{account}` from the keyring: {err}");
        }
    }
    writes
        .set
        .iter()
        .map(|(location, value)| WriteResult {
            location: location.clone(),
            stored: store_verified(store, &location.account(), value),
            value: value.clone(),
        })
        .collect()
}

/// How settling a [`WriteResult`] changed the in-memory settings / profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// A value moved out of the file (keyring confirmed a migrated value) or back into it
    /// (keyring refused a new value): save the file.
    Changed,
    Unchanged,
    /// Stored, but nothing refers to it any more (removed or changed meanwhile): delete it.
    Orphaned,
}

/// Settle one written entry of `map` whose keyring entries are listed in `keys`.
pub fn settle_entry(
    map: &mut BTreeMap<String, String>,
    keys: &mut Vec<String>,
    key: &str,
    value: &str,
    stored: bool,
) -> Settled {
    let referenced = keys.iter().any(|k| k == key);
    match (stored, map.get(key)) {
        // Migrated value confirmed: take it out of the file.
        (true, Some(current)) if current == value && !referenced => {
            map.remove(key);
            keys.push(key.to_string());
            Settled::Changed
        }
        (true, Some(_)) => {
            if referenced {
                Settled::Unchanged
            } else {
                Settled::Orphaned
            }
        }
        (true, None) if referenced => Settled::Unchanged,
        (true, None) => Settled::Orphaned,
        // New value refused: back to plain text.
        (false, None) if referenced => {
            map.insert(key.to_string(), value.to_string());
            keys.retain(|k| k != key);
            Settled::Changed
        }
        (false, _) => Settled::Unchanged,
    }
}

/// Settle a single optional value (bearer token, speech API key) flagged by `in_keyring`.
pub fn settle_value(
    slot: &mut Option<String>,
    in_keyring: &mut bool,
    value: &str,
    stored: bool,
) -> Settled {
    match (stored, slot.as_deref()) {
        (true, Some(current)) if current == value && !*in_keyring => {
            *slot = None;
            *in_keyring = true;
            Settled::Changed
        }
        (true, Some(_)) => Settled::Orphaned,
        (true, None) if *in_keyring => Settled::Unchanged,
        (true, None) => Settled::Orphaned,
        (false, None) if *in_keyring => {
            *slot = Some(value.to_string());
            *in_keyring = false;
            Settled::Changed
        }
        (false, _) => Settled::Unchanged,
    }
}

/// Result of moving values into the keyring.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SecureOutcome {
    /// Values now in the keyring (and gone from the files).
    pub moved: usize,
    /// Values kept in plain text because the keyring did not take them.
    pub kept_plaintext: usize,
}

impl SecureOutcome {
    pub fn add(&mut self, other: SecureOutcome) {
        self.moved += other.moved;
        self.kept_plaintext += other.kept_plaintext;
    }

    pub fn of(results: &[WriteResult]) -> Self {
        let moved = results.iter().filter(|r| r.stored).count();
        Self {
            moved,
            kept_plaintext: results.len() - moved,
        }
    }
}

static PLAINTEXT_WARNED: AtomicBool = AtomicBool::new(false);

/// The warning to show when values had to stay in plain text: once per process.
pub fn plaintext_warning_once(outcome: &SecureOutcome) -> Option<String> {
    (outcome.kept_plaintext > 0 && !PLAINTEXT_WARNED.swap(true, Ordering::SeqCst)).then(|| {
        "No system keyring available: secrets are stored in plain text in settings.json / \
         agents.json"
            .to_string()
    })
}

// ---------------------------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------------------------

/// The preset's server with its keyring values filled back in. A missing or unreadable value
/// is logged and left out.
pub fn resolve_preset(preset: &McpServerPreset, store: &dyn SecretStore) -> McpServerConfig {
    let mut server = preset.server.clone();
    for key in &preset.secret_keys {
        if let Some(value) = lookup_logged(store, &SecretLocation::mcp(&preset.server, key)) {
            secret_map_mut(&mut server).insert(key.clone(), value);
        }
    }
    server
}

fn lookup_logged(store: &dyn SecretStore, location: &SecretLocation) -> Option<String> {
    let account = location.account();
    match store.get(&account) {
        Ok(Some(value)) => Some(value),
        Ok(None) => {
            tracing::warn!("Secret `{account}` is missing from the keyring");
            None
        }
        Err(err) => {
            tracing::warn!("Could not read secret `{account}` from the keyring: {err}");
            None
        }
    }
}

fn request_setup(
    req: &mut AgentRequest,
) -> Option<(
    Option<&mut AgentLaunchTarget>,
    &mut crate::services::agent::SessionSetupOptions,
)> {
    match req {
        AgentRequest::Connect { target, setup, .. } => Some((Some(target), setup)),
        AgentRequest::NewSession { setup, .. }
        | AgentRequest::ResumeSession { setup, .. }
        | AgentRequest::DelegatedFork { setup, .. }
        | AgentRequest::ForkSession { setup, .. } => Some((None, setup)),
        _ => None,
    }
}

/// Whether `req` refers to keyring values that must be filled in before it is sent.
pub fn has_secret_refs(req: &AgentRequest) -> bool {
    match req {
        AgentRequest::Connect { setup, .. }
        | AgentRequest::NewSession { setup, .. }
        | AgentRequest::ResumeSession { setup, .. }
        | AgentRequest::DelegatedFork { setup, .. }
        | AgentRequest::ForkSession { setup, .. } => !setup.secret_refs.is_empty(),
        _ => false,
    }
}

/// Fill the values `req` refers to (`SessionSetupOptions::secret_refs`) back in: MCP env
/// vars / headers into `setup.mcp_servers`, agent env vars / headers / bearer token into the
/// `Connect` target. `lookup` is only asked for values that have a place in `req`; a `None`
/// leaves the value out.
pub fn resolve_request(
    req: &mut AgentRequest,
    mut lookup: impl FnMut(&SecretLocation) -> Option<String>,
) {
    let Some((mut target, setup)) = request_setup(req) else {
        return;
    };
    for location in std::mem::take(&mut setup.secret_refs) {
        match &location {
            SecretLocation::Mcp { preset, key, .. } => {
                let Some(server) = setup
                    .mcp_servers
                    .iter_mut()
                    .find(|server| server.name() == preset)
                else {
                    continue;
                };
                if let Some(value) = lookup(&location) {
                    secret_map_mut(server).insert(key.clone(), value);
                }
            }
            SecretLocation::Agent { kind, key, .. } => {
                let slot = match (kind, target.as_deref_mut()) {
                    (
                        SecretKind::Env,
                        Some(
                            AgentLaunchTarget::Profile { env, .. }
                            | AgentLaunchTarget::Registry { env, .. },
                        ),
                    ) => AgentSlot::Map(env),
                    (SecretKind::Header, Some(AgentLaunchTarget::Remote { headers, .. })) => {
                        AgentSlot::Map(headers)
                    }
                    (SecretKind::Token, Some(AgentLaunchTarget::Remote { bearer_token, .. })) => {
                        AgentSlot::Token(bearer_token)
                    }
                    _ => continue,
                };
                let Some(value) = lookup(&location) else {
                    continue;
                };
                match slot {
                    AgentSlot::Map(map) => {
                        map.insert(key.clone(), value);
                    }
                    AgentSlot::Token(token) => *token = Some(value),
                }
            }
            SecretLocation::SpeechApiKey => {}
        }
    }
}

enum AgentSlot<'a> {
    Map(&'a mut BTreeMap<String, String>),
    Token(&'a mut Option<String>),
}

/// Fill the speech API key back in when it lives in the keyring.
pub fn resolve_speech(
    settings: &mut SpeechSettings,
    mut lookup: impl FnMut(&SecretLocation) -> Option<String>,
) {
    if settings.api_key_in_keyring && settings.api_key.is_none() {
        settings.api_key = lookup(&SecretLocation::SpeechApiKey);
    }
}

// ---------------------------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------------------------

type Job = Box<dyn FnOnce(&mut WorkerState) + Send>;

struct WorkerState {
    store: Arc<dyn SecretStore>,
    /// Values the keyring refused, by account, until the UI has them back in plain text.
    refused: HashMap<String, String>,
}

impl WorkerState {
    fn write(&mut self, writes: &SecretWrites) -> Vec<WriteResult> {
        let results = apply_writes(writes, &*self.store);
        for location in &writes.delete {
            self.refused.remove(&location.account());
        }
        for result in &results {
            let account = result.location.account();
            if result.stored {
                self.refused.remove(&account);
            } else {
                self.refused.insert(account, result.value.clone());
            }
        }
        results
    }

    fn lookup(&self, location: &SecretLocation) -> Option<String> {
        if let Some(value) = self.refused.get(&location.account()) {
            return Some(value.clone());
        }
        lookup_logged(&*self.store, location)
    }
}

/// One thread that does all keyring I/O, in the order the jobs were queued (see the module
/// docs). Cheap to clone; the thread ends when the last handle is dropped.
#[derive(Clone)]
pub struct SecretsWorker {
    tx: async_channel::Sender<Job>,
}

impl SecretsWorker {
    /// Thread name of the worker (tests check that the store is only used there).
    pub const THREAD_NAME: &'static str = "agentpool-secrets";

    pub fn start(store: Arc<dyn SecretStore>) -> Self {
        let (tx, rx) = async_channel::unbounded::<Job>();
        let spawned = std::thread::Builder::new()
            .name(Self::THREAD_NAME.to_string())
            .spawn(move || {
                let mut state = WorkerState {
                    store,
                    refused: HashMap::new(),
                };
                while let Ok(job) = rx.recv_blocking() {
                    job(&mut state);
                }
            });
        if let Err(err) = spawned {
            tracing::error!("Could not start the secrets worker thread: {err}");
        }
        Self { tx }
    }

    /// Queue `f` now (so the order of calls is the order of execution); the returned future
    /// gives its result, `None` if the worker is gone.
    fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut WorkerState) -> T + Send + 'static,
    ) -> impl Future<Output = Option<T>> + Send + 'static {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        let job: Job = Box::new(move |state| {
            let _ = reply_tx.try_send(f(state));
        });
        let queued = self.tx.try_send(job).is_ok();
        async move {
            if queued {
                reply_rx.recv().await.ok()
            } else {
                None
            }
        }
    }

    /// Run planned writes; queued immediately, results when awaited.
    pub fn write(
        &self,
        writes: SecretWrites,
    ) -> impl Future<Output = Vec<WriteResult>> + Send + 'static {
        let fut = self.call(move |state| state.write(&writes));
        async move { fut.await.unwrap_or_default() }
    }

    /// `req` with its keyring references filled in ([`resolve_request`]).
    pub fn resolve_request(
        &self,
        req: AgentRequest,
    ) -> impl Future<Output = AgentRequest> + Send + 'static {
        let fallback = req.clone();
        let fut = self.call(move |state| {
            let mut req = req;
            resolve_request(&mut req, |location| state.lookup(location));
            req
        });
        async move {
            fut.await.unwrap_or_else(|| {
                tracing::error!("Secrets worker is gone; sending the request without secrets");
                fallback
            })
        }
    }

    /// `settings` with the speech API key filled in ([`resolve_speech`]).
    pub fn resolve_speech(
        &self,
        settings: SpeechSettings,
    ) -> impl Future<Output = SpeechSettings> + Send + 'static {
        let fallback = settings.clone();
        let fut = self.call(move |state| {
            let mut settings = settings;
            resolve_speech(&mut settings, |location| state.lookup(location));
            settings
        });
        async move { fut.await.unwrap_or(fallback) }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::services::agent::SessionSetupOptions;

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

    fn stdio(name: &str, env: &[(&str, &str)]) -> McpServerConfig {
        McpServerConfig::Stdio {
            name: name.into(),
            command: PathBuf::from("npx"),
            args: vec!["server".into()],
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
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
    fn accounts_of_every_location() {
        let http = McpServerConfig::Http {
            name: "search".into(),
            url: String::new(),
            headers: BTreeMap::new(),
        };
        assert_eq!(
            SecretLocation::mcp(&stdio("gh", &[]), "GITHUB_TOKEN").account(),
            "mcp/gh/env/GITHUB_TOKEN"
        );
        assert_eq!(
            account("search", &http, "Authorization"),
            "mcp/search/header/Authorization"
        );
        let agent = |kind, key: &str| SecretLocation::Agent {
            profile: "claude".into(),
            kind,
            key: key.into(),
        };
        assert_eq!(
            agent(SecretKind::Env, "ANTHROPIC_API_KEY").account(),
            "agent/claude/env/ANTHROPIC_API_KEY"
        );
        assert_eq!(
            agent(SecretKind::Header, "X-Api-Key").account(),
            "agent/claude/header/X-Api-Key"
        );
        assert_eq!(agent(SecretKind::Token, "").account(), "agent/claude/token");
        assert_eq!(SecretLocation::SpeechApiKey.account(), "speech/api_key");
    }

    #[test]
    fn writes_delete_first_then_store_and_read_back() {
        let store = MemoryStore::default();
        let gh = SecretLocation::mcp(&stdio("gh", &[]), "GITHUB_TOKEN");
        store.set(&gh.account(), "old").unwrap();
        store.set("mcp/gone/env/X_TOKEN", "x").unwrap();
        let writes = SecretWrites {
            delete: vec![
                gh.clone(),
                SecretLocation::Mcp {
                    preset: "gone".into(),
                    kind: SecretKind::Env,
                    key: "X_TOKEN".into(),
                },
            ],
            set: vec![(gh.clone(), "ghp_new".into())],
        };
        assert!(!format!("{writes:?}").contains("ghp_new"));
        let results = apply_writes(&writes, &store);
        assert_eq!(results.len(), 1);
        assert!(results[0].stored);
        assert!(!format!("{results:?}").contains("ghp_new"));
        assert_eq!(
            store.entries(),
            HashMap::from([(gh.account(), "ghp_new".to_string())])
        );
        assert_eq!(
            SecureOutcome::of(&results),
            SecureOutcome {
                moved: 1,
                kept_plaintext: 0
            }
        );
    }

    #[test]
    fn unavailable_or_forgetful_stores_report_values_as_not_stored() {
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
        let writes = SecretWrites {
            delete: vec![SecretLocation::SpeechApiKey],
            set: vec![(SecretLocation::SpeechApiKey, "k".into())],
        };
        for store in [&UnavailableStore as &dyn SecretStore, &Forgetful] {
            let results = apply_writes(&writes, store);
            assert_eq!(
                SecureOutcome::of(&results),
                SecureOutcome {
                    moved: 0,
                    kept_plaintext: 1
                }
            );
        }
        let outcome = SecureOutcome {
            moved: 0,
            kept_plaintext: 1,
        };
        let first = plaintext_warning_once(&outcome);
        assert!(first.is_some_and(|w| w.contains("plain text")));
        assert_eq!(plaintext_warning_once(&outcome), None);
    }

    #[test]
    fn settling_moves_confirmed_values_out_and_refused_values_back() {
        let mut map = BTreeMap::from([("API_KEY".to_string(), "k1".to_string())]);
        let mut keys = Vec::new();
        // Migration: plain text stays until the keyring confirms.
        assert_eq!(
            settle_entry(&mut map, &mut keys, "API_KEY", "k1", false),
            Settled::Unchanged
        );
        assert_eq!(
            settle_entry(&mut map, &mut keys, "API_KEY", "k1", true),
            Settled::Changed
        );
        assert!(map.is_empty());
        assert_eq!(keys, vec!["API_KEY"]);
        // A new value taken out eagerly: confirmed is a no-op, refused goes back.
        assert_eq!(
            settle_entry(&mut map, &mut keys, "API_KEY", "k2", true),
            Settled::Unchanged
        );
        assert_eq!(
            settle_entry(&mut map, &mut keys, "API_KEY", "k2", false),
            Settled::Changed
        );
        assert_eq!(map.get("API_KEY").map(String::as_str), Some("k2"));
        assert!(keys.is_empty());
        // Changed meanwhile, or removed: the stored copy is orphaned.
        assert_eq!(
            settle_entry(&mut map, &mut keys, "API_KEY", "k1", true),
            Settled::Orphaned
        );
        assert_eq!(
            settle_entry(&mut map, &mut keys, "GONE_KEY", "x", true),
            Settled::Orphaned
        );

        let (mut slot, mut in_keyring) = (Some("tok".to_string()), false);
        assert_eq!(
            settle_value(&mut slot, &mut in_keyring, "tok", true),
            Settled::Changed
        );
        assert_eq!((slot.as_deref(), in_keyring), (None, true));
        assert_eq!(
            settle_value(&mut slot, &mut in_keyring, "tok2", false),
            Settled::Changed
        );
        assert_eq!((slot.as_deref(), in_keyring), (Some("tok2"), false));
        assert_eq!(
            settle_value(&mut slot, &mut in_keyring, "tok", true),
            Settled::Orphaned
        );
    }

    #[test]
    fn requests_get_mcp_and_agent_secrets_filled_in() {
        let store = MemoryStore::default();
        let gh = SecretLocation::mcp(&stdio("gh", &[]), "GITHUB_TOKEN");
        let token = SecretLocation::Agent {
            profile: "remote".into(),
            kind: SecretKind::Token,
            key: String::new(),
        };
        let header = SecretLocation::Agent {
            profile: "remote".into(),
            kind: SecretKind::Header,
            key: "X-Api-Key".into(),
        };
        let env = SecretLocation::Agent {
            profile: "remote".into(),
            kind: SecretKind::Env,
            key: "ANTHROPIC_API_KEY".into(),
        };
        store.set(&gh.account(), "ghp_x").unwrap();
        store.set(&token.account(), "tok").unwrap();
        store.set(&header.account(), "hdr").unwrap();
        store.set(&env.account(), "unused").unwrap();
        let setup = SessionSetupOptions {
            mcp_servers: vec![stdio("gh", &[("LOG_LEVEL", "debug")])],
            secret_refs: vec![gh.clone(), token.clone(), header.clone(), env.clone()],
            ..Default::default()
        };
        let mut req = AgentRequest::Connect {
            target: AgentLaunchTarget::Remote {
                name: "Remote".into(),
                url: "wss://example.com/acp".into(),
                bearer_token: None,
                headers: BTreeMap::new(),
            },
            cwd: PathBuf::from("/tmp"),
            setup,
        };
        assert!(has_secret_refs(&req));
        let mut asked = Vec::new();
        resolve_request(&mut req, |location| {
            asked.push(location.account());
            store.get(&location.account()).unwrap()
        });
        // The env var has no place in a remote target, so it is not even read.
        assert_eq!(asked.len(), 3, "{asked:?}");
        assert!(!has_secret_refs(&req));
        let AgentRequest::Connect { target, setup, .. } = req else {
            unreachable!()
        };
        assert_eq!(
            target,
            AgentLaunchTarget::Remote {
                name: "Remote".into(),
                url: "wss://example.com/acp".into(),
                bearer_token: Some("tok".into()),
                headers: BTreeMap::from([("X-Api-Key".to_string(), "hdr".to_string())]),
            }
        );
        assert_eq!(
            setup.mcp_servers,
            vec![stdio(
                "gh",
                &[("LOG_LEVEL", "debug"), ("GITHUB_TOKEN", "ghp_x")]
            )]
        );

        // Session requests: MCP servers only; agent references are skipped.
        let mut req = AgentRequest::NewSession {
            cwd: None,
            setup: SessionSetupOptions {
                mcp_servers: vec![stdio("gh", &[])],
                secret_refs: vec![gh, env],
                ..Default::default()
            },
            delegation_id: None,
        };
        resolve_request(&mut req, |location| store.get(&location.account()).unwrap());
        let AgentRequest::NewSession { setup, .. } = req else {
            unreachable!()
        };
        assert_eq!(
            setup.mcp_servers,
            vec![stdio("gh", &[("GITHUB_TOKEN", "ghp_x")])]
        );
    }

    #[test]
    fn speech_key_is_filled_in_only_when_in_the_keyring() {
        let mut settings = SpeechSettings::default();
        resolve_speech(&mut settings, |_| panic!("not in the keyring"));
        assert_eq!(settings.api_key, None);
        settings.api_key_in_keyring = true;
        resolve_speech(&mut settings, |location| {
            (location == &SecretLocation::SpeechApiKey).then(|| "gsk".to_string())
        });
        assert_eq!(settings.api_key.as_deref(), Some("gsk"));
    }

    #[test]
    fn worker_runs_jobs_in_order_on_its_own_thread_and_remembers_refused_values() {
        /// Records the thread of every call; refuses writes to `refuse/*`.
        #[derive(Default)]
        struct Recording {
            inner: MemoryStore,
            threads: Mutex<Vec<String>>,
        }
        impl Recording {
            fn record(&self) {
                let name = std::thread::current().name().unwrap_or("?").to_string();
                self.threads.lock().unwrap().push(name);
            }
        }
        impl SecretStore for Recording {
            fn get(&self, account: &str) -> anyhow::Result<Option<String>> {
                self.record();
                self.inner.get(account)
            }
            fn set(&self, account: &str, value: &str) -> anyhow::Result<()> {
                self.record();
                anyhow::ensure!(!account.starts_with("agent/refuse/"), "locked");
                self.inner.set(account, value)
            }
            fn delete(&self, account: &str) -> anyhow::Result<()> {
                self.record();
                self.inner.delete(account)
            }
        }

        let store = Arc::new(Recording::default());
        let worker = SecretsWorker::start(store.clone());
        let refused = SecretLocation::Agent {
            profile: "refuse".into(),
            kind: SecretKind::Token,
            key: String::new(),
        };
        // Queued before the read, so the read sees both values even before anyone awaits.
        let written = worker.write(SecretWrites {
            delete: Vec::new(),
            set: vec![
                (SecretLocation::SpeechApiKey, "gsk".into()),
                (refused.clone(), "tok".into()),
            ],
        });
        let speech = worker.resolve_speech(SpeechSettings {
            api_key_in_keyring: true,
            ..SpeechSettings::default()
        });
        let req = worker.resolve_request(AgentRequest::Connect {
            target: AgentLaunchTarget::Remote {
                name: "r".into(),
                url: "wss://example.com".into(),
                bearer_token: None,
                headers: BTreeMap::new(),
            },
            cwd: PathBuf::from("/tmp"),
            setup: SessionSetupOptions {
                secret_refs: vec![refused],
                ..Default::default()
            },
        });
        let (speech, req, written) =
            smol::block_on(async { (speech.await, req.await, written.await) });
        assert_eq!(speech.api_key.as_deref(), Some("gsk"));
        assert!(matches!(
            req,
            AgentRequest::Connect {
                target: AgentLaunchTarget::Remote { bearer_token: Some(ref t), .. },
                ..
            } if t == "tok"
        ));
        assert_eq!(
            written.iter().map(|r| r.stored).collect::<Vec<_>>(),
            vec![true, false]
        );
        let threads = store.threads.lock().unwrap().clone();
        assert!(!threads.is_empty());
        assert!(
            threads.iter().all(|t| t == SecretsWorker::THREAD_NAME),
            "{threads:?}"
        );
    }
}
