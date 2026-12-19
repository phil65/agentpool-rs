//! Keyring wiring of [`AppState`]: MCP presets, agent profiles and the speech key keep their
//! secrets in the system keyring (design and threading: `agentpool_core::secrets`).
//!
//! The UI thread only plans: it takes new values out of the settings / profiles right away,
//! keeps references in `session_setup` and hands the planned writes to the runtime's secrets
//! worker ([`AppState::submit_secret_writes`]). Results come back through the UI inbox
//! (`UiInboxEvent::SecretsWritten`, [`AppState::on_secrets_written`]); requests are filled
//! in by the connection forwarder in `worker.rs`. Without a runtime (tests, `--demo`) the
//! writes run right here against the in-memory store.

use agentpool_core::{
    secrets::{
        self, SecretLocation, SecretWrites, SecureOutcome, Settled, WriteResult,
        plaintext_warning_once,
    },
    services::agent::SessionSetupOptions,
};
use rune::TextEdit;

use crate::state::AppState;

impl AppState {
    /// Run planned keyring writes: on the secrets worker when the runtime runs, else (tests,
    /// `--demo`) synchronously against the process store, an in-memory one there.
    pub fn submit_secret_writes(&mut self, writes: SecretWrites) {
        if writes.is_empty() {
            return;
        }
        if let Some(rt) = &self.runtime {
            rt.write_secrets(writes);
            return;
        }
        let results = secrets::apply_writes(&writes, &*secrets::store());
        self.on_secrets_written(results);
    }

    /// Settle keyring write results into settings / profiles: confirmed migrated values leave
    /// the files, refused new values go back in as plain text (with a one-time warning),
    /// stored values nothing refers to any more are deleted.
    pub fn on_secrets_written(&mut self, results: Vec<WriteResult>) {
        let mut settings_changed = false;
        let mut speech_changed = false;
        let mut profiles_changed = false;
        let mut orphaned = SecretWrites::default();
        for result in &results {
            let settled = match &result.location {
                SecretLocation::Agent { .. } => {
                    let settled = self.agent_profiles.settle_secret(result);
                    profiles_changed |= settled == Some(Settled::Changed);
                    settled
                }
                location => {
                    let settled = self.settings_store.settings_mut().settle_secret(result);
                    let changed = settled == Some(Settled::Changed);
                    settings_changed |= changed;
                    speech_changed |= changed && *location == SecretLocation::SpeechApiKey;
                    settled
                }
            };
            if settled == Some(Settled::Orphaned) {
                orphaned.delete.push(result.location.clone());
            }
        }
        if settings_changed {
            self.refresh_mcp_setup();
            self.persist_settings();
        }
        if speech_changed {
            let speech = &self.settings_store.settings().speech;
            self.settings_form.speech_api_key = TextEdit::new(if speech.api_key_in_keyring {
                secrets::MASK.to_string()
            } else {
                speech.api_key.clone().unwrap_or_default()
            });
        }
        if profiles_changed && let Err(err) = self.agent_profiles.save() {
            tracing::warn!(
                "Could not save `{}`: {err}",
                self.agent_profiles.path().display()
            );
        }
        if profiles_changed && self.runtime.is_some() {
            self.ensure_saved_agent_connections();
        }
        if let Some(warning) = plaintext_warning_once(&SecureOutcome::of(&results)) {
            self.toast = Some(warning);
        }
        // Deletions report no results, so this does not come back here.
        self.submit_secret_writes(orphaned);
    }

    /// Start moving plain-text secrets of `settings.json` and `agents.json` into the keyring.
    /// They stay in the files (and in requests) until the keyring has confirmed them.
    pub fn start_secrets_migration(&mut self) {
        let mut writes = self.settings_store.settings().plaintext_secrets();
        writes.extend(self.agent_profiles.plaintext_secrets());
        self.submit_secret_writes(writes);
    }

    /// Enabled MCP presets into `session_setup`, without their keyring values but with the
    /// references to fill them in with.
    pub fn refresh_mcp_setup(&mut self) {
        let (servers, refs) = self.settings_store.settings().enabled_mcp_setup();
        self.session_setup.mcp_servers = servers;
        self.session_setup.secret_refs = refs;
    }

    /// Setup for a `Connect` to `profile_id`: also refers to the profile's keyring values
    /// (env vars, headers, bearer token).
    pub fn connect_setup_for_profile(&self, profile_id: Option<&str>) -> SessionSetupOptions {
        let mut setup = self.session_setup_for_profile(profile_id);
        if let Some(profile) = profile_id.and_then(|id| self.agent_profiles.find(id)) {
            setup.secret_refs.extend(profile.secret_refs());
        }
        setup
    }

    pub fn toggle_mcp_preset(&mut self, ix: usize) {
        if let Some(p) = self
            .settings_store
            .settings_mut()
            .mcp_server_presets
            .get_mut(ix)
        {
            p.enabled = !p.enabled;
        }
        self.refresh_mcp_setup();
        self.persist_settings();
    }

    /// Remove the MCP preset at `ix` and its keyring entries.
    pub fn remove_mcp_preset(&mut self, ix: usize) {
        let Some((_, writes)) = self.settings_store.settings_mut().remove_mcp_preset(ix) else {
            return;
        };
        self.refresh_mcp_setup();
        self.persist_settings();
        self.submit_secret_writes(writes);
    }

    /// Remove an agent profile, save `agents.json` and delete its keyring entries.
    pub fn remove_agent_profile(&mut self, id: &str) {
        let Some(writes) = self.agent_profiles.remove_secured(id) else {
            return;
        };
        if let Err(err) = self.agent_profiles.save() {
            tracing::warn!(
                "Could not save `{}`: {err}",
                self.agent_profiles.path().display()
            );
        }
        if self.selected_profile_id.as_deref() == Some(id) {
            self.selected_profile_id = self.agent_profiles.default_profile().map(|p| p.id.clone());
        }
        if self.agents_modal.editing_id.as_deref() == Some(id) {
            self.cancel_agent_profile_edit();
        }
        self.submit_secret_writes(writes);
        self.sync_workspace_mcp_snapshot();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    use agentpool_core::{
        secrets::{MemoryStore, SecretStore, SecretsWorker},
        services::agent::{
            AgentLaunchTarget, AgentProfile, AgentProfileStore, AgentRequest, McpServerConfig,
        },
        settings::{AppSettingsStore, McpServerPreset},
    };
    use async_channel::Receiver;

    use super::*;
    use crate::state::AgentFormMode;
    use crate::worker::{UiInboxEvent, WorkerRuntime};

    /// Keyring double: the secrets worker waits at a gate before each call (so the UI runs
    /// ahead of it), every call records the thread it ran on, and writes to
    /// `agent/locked/*` are refused.
    #[derive(Default)]
    struct GatedStore {
        inner: MemoryStore,
        open: Mutex<bool>,
        opened: Condvar,
        threads: Mutex<Vec<String>>,
    }

    impl GatedStore {
        fn enter(&self) {
            let name = std::thread::current().name().unwrap_or("?").to_string();
            if name == SecretsWorker::THREAD_NAME {
                let open = self.open.lock().unwrap();
                let (_open, timeout) = self
                    .opened
                    .wait_timeout_while(open, Duration::from_secs(20), |open| !*open)
                    .unwrap();
                assert!(!timeout.timed_out(), "gate never opened");
            }
            self.threads.lock().unwrap().push(name);
        }

        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }

        fn threads(&self) -> Vec<String> {
            self.threads.lock().unwrap().clone()
        }
    }

    impl SecretStore for GatedStore {
        fn get(&self, account: &str) -> anyhow::Result<Option<String>> {
            self.enter();
            self.inner.get(account)
        }
        fn set(&self, account: &str, value: &str) -> anyhow::Result<()> {
            self.enter();
            anyhow::ensure!(!account.starts_with("agent/locked/"), "collection locked");
            self.inner.set(account, value)
        }
        fn delete(&self, account: &str) -> anyhow::Result<()> {
            self.enter();
            self.inner.delete(account)
        }
    }

    fn recv<T>(rx: &Receiver<T>) -> T {
        smol::block_on(smol::future::or(
            async { rx.recv().await.expect("channel open") },
            async {
                smol::Timer::after(Duration::from_secs(20)).await;
                panic!("timed out waiting for the background worker")
            },
        ))
    }

    fn github(token: &str) -> McpServerConfig {
        McpServerConfig::Stdio {
            name: "github".into(),
            command: PathBuf::from("npx"),
            args: Vec::new(),
            env: BTreeMap::from([("GITHUB_TOKEN".to_string(), token.to_string())]),
        }
    }

    /// An app whose files live in a temp dir and whose runtime uses `store` for secrets.
    fn app_with_runtime(tag: &str, store: Arc<dyn SecretStore>) -> (AppState, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "agentpool-app-secrets-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = AppState::init();
        s.settings_store = AppSettingsStore::empty(dir.join("settings.json"));
        s.agent_profiles = AgentProfileStore::empty(dir.join("agents.json"));
        s.runtime = Some(WorkerRuntime::start_with_secret_store(
            s.inbox_tx.clone(),
            Arc::new(|| {}),
            store,
        ));
        (s, dir)
    }

    /// Wait for the next `SecretsWritten` and settle it, as `AppState::poll` does.
    fn settle_next(s: &mut AppState) -> Vec<WriteResult> {
        loop {
            if let UiInboxEvent::SecretsWritten(results) = recv(&s.inbox_rx) {
                s.on_secrets_written(results.clone());
                return results;
            }
        }
    }

    #[test]
    fn ui_paths_leave_keyring_io_to_the_secrets_thread() {
        let store = Arc::new(GatedStore::default());
        let (mut s, dir) = app_with_runtime("threads", store.clone());
        let rt = s.runtime.clone().expect("runtime");
        let (ui_tx, resolved_rx) = rt.spawn_secret_forwarder();
        s.connections[0].request_tx = ui_tx;

        // Startup: a plain-text MCP secret to migrate.
        s.settings_store.settings_mut().mcp_server_presets =
            vec![McpServerPreset::enabled(github("ghp_plain"))];
        s.refresh_mcp_setup();
        s.start_secrets_migration();
        // A remote agent with a bearer token, typed into the form.
        s.agents_modal.form_mode = AgentFormMode::Remote;
        s.agents_modal.name = TextEdit::new("Remote");
        s.agents_modal.url = TextEdit::new("wss://agents.example/acp");
        s.agents_modal.bearer_token = TextEdit::new("tok-typed");
        s.save_agent_profile_form();
        // A speech API key, saved from the settings form.
        s.settings_form.speech_api_key = TextEdit::new("gsk-typed");
        s.save_settings_form();
        // Connect while the keyring is still busy.
        s.connect_profile_by_id("remote");

        // Everything above returned without a single keyring call.
        assert!(store.threads().is_empty(), "{:?}", store.threads());
        let profile = s.agent_profiles.find("remote").expect("profile saved");
        assert_eq!(profile.secret_refs().len(), 1);
        let raw = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(!raw.contains("tok-typed"), "{raw}");
        assert!(s.settings_store.settings().speech.api_key.is_none());
        // Migrated values stay until confirmed.
        assert!(s.session_setup.secret_refs.is_empty());

        store.open();
        // The Connect left the forwarder with the token (queued after its write) and the
        // not yet migrated MCP value inline.
        let AgentRequest::Connect { target, setup, .. } = recv(&resolved_rx) else {
            panic!("expected Connect");
        };
        assert!(matches!(
            target,
            AgentLaunchTarget::Remote { bearer_token: Some(ref t), .. } if t == "tok-typed"
        ));
        assert_eq!(setup.mcp_servers, vec![github("ghp_plain")]);
        assert!(setup.secret_refs.is_empty());

        for _ in 0..3 {
            assert!(settle_next(&mut s).iter().all(|r| r.stored));
        }
        let preset = &s.settings_store.settings().mcp_server_presets[0];
        assert_eq!(preset.secret_keys, vec!["GITHUB_TOKEN"]);
        assert_eq!(s.session_setup.secret_refs.len(), 1);
        // Reopened, the settings form shows the mask for the stored key.
        let form = crate::state::SettingsFormState::from_settings(s.settings_store.settings());
        assert_eq!(form.speech_api_key.text, secrets::MASK);

        // After the migration the MCP value travels as a reference.
        s.create_new_session();
        let req = recv(&resolved_rx);
        let (AgentRequest::NewSession { setup, .. } | AgentRequest::Connect { setup, .. }) = req
        else {
            panic!("expected a session request, got {req:?}");
        };
        assert_eq!(setup.mcp_servers, vec![github("ghp_plain")]);

        // Removing the profile and the preset deletes their entries (on the worker).
        s.remove_agent_profile("remote");
        s.remove_mcp_preset(0);
        let entries = || store.inner.entries();
        for _ in 0..200 {
            if entries().len() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            entries().into_keys().collect::<Vec<_>>(),
            vec!["speech/api_key".to_string()]
        );

        let threads = store.threads();
        assert!(!threads.is_empty());
        assert!(
            threads.iter().all(|t| t == SecretsWorker::THREAD_NAME),
            "keyring used off the secrets thread: {threads:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refused_values_go_back_to_plain_text_with_a_warning() {
        let store = Arc::new(GatedStore::default());
        store.open();
        let (mut s, dir) = app_with_runtime("refused", store.clone());
        let profile = AgentProfile::remote(
            "locked",
            "Locked",
            "wss://agents.example/acp",
            Some("tok-kept".into()),
            BTreeMap::new(),
        );
        let writes = s.agent_profiles.upsert_secured(profile.clone(), &[]);
        assert!(
            s.agent_profiles
                .find("locked")
                .unwrap()
                .bearer_token_in_keyring
        );
        s.submit_secret_writes(writes);
        let results = settle_next(&mut s);
        assert_eq!(results.len(), 1);
        assert!(!results[0].stored);
        assert_eq!(s.agent_profiles.find("locked"), Some(&profile));
        let raw = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(raw.contains("tok-kept"), "{raw}");
        // The warning is once per process; another test may have shown it already.
        let _ = s.toast.take();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_runtime_writes_run_synchronously_in_memory() {
        let mut s = AppState::init();
        assert!(s.runtime.is_none());
        let dir = std::env::temp_dir().join(format!("agentpool-app-sync-{}", std::process::id()));
        s.agent_profiles = AgentProfileStore::empty(dir.join("agents.json"));
        let profile = AgentProfile::registry(
            "sync-claude",
            "Claude",
            "claude-acp",
            BTreeMap::from([("ANTHROPIC_API_KEY".to_string(), "sk-sync".to_string())]),
        );
        let writes = s.agent_profiles.upsert_secured(profile, &[]);
        s.submit_secret_writes(writes);
        assert_eq!(
            secrets::store()
                .get("agent/sync-claude/env/ANTHROPIC_API_KEY")
                .unwrap()
                .as_deref(),
            Some("sk-sync")
        );
        let setup = s.connect_setup_for_profile(Some("sync-claude"));
        assert_eq!(setup.secret_refs.len(), 1);
        s.remove_agent_profile("sync-claude");
        assert_eq!(
            secrets::store()
                .get("agent/sync-claude/env/ANTHROPIC_API_KEY")
                .unwrap(),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_edited_profile_keeps_its_id_options_and_keyring_values() {
        let mut s = AppState::init();
        assert!(s.runtime.is_none());
        let dir = std::env::temp_dir().join(format!("agentpool-app-edit-{}", std::process::id()));
        s.agent_profiles = AgentProfileStore::empty(dir.join("agents.json"));
        let mut profile = AgentProfile::remote(
            "edit-remote",
            "Remote",
            "wss://agents.example/acp",
            Some("tok-edit".into()),
            BTreeMap::from([
                ("X-Api-Key".to_string(), "hdr-edit".to_string()),
                ("X-Workspace".to_string(), "core".to_string()),
            ]),
        );
        profile
            .default_config_options
            .insert("model".into(), serde_json::json!("opus"));
        let writes = s.agent_profiles.upsert_secured(profile, &[]);
        s.submit_secret_writes(writes);

        // The form shows the profile, with the keyring values masked.
        s.open_agent_profile_editor("edit-remote");
        assert_eq!(s.agents_modal.form_mode, AgentFormMode::Remote);
        assert_eq!(s.agents_modal.name.text, "Remote");
        assert_eq!(s.agents_modal.url.text, "wss://agents.example/acp");
        assert_eq!(s.agents_modal.bearer_token.text, secrets::MASK);
        assert!(s.agents_modal.headers.text.contains("X-Workspace: core"));
        assert!(!s.agents_modal.headers.text.contains("hdr-edit"));

        s.agents_modal.name = TextEdit::new("Remote (prod)");
        s.agents_modal.url = TextEdit::new("https://agents.example/api/acp");
        s.save_agent_profile_form();
        assert_eq!(s.agents_modal.form_error, None);
        assert_eq!(s.agents_modal.editing_id, None);
        assert_eq!(s.agent_profiles.profiles().len(), 1);
        let saved = s.agent_profiles.find("edit-remote").expect("same id");
        assert_eq!(saved.name, "Remote (prod)");
        assert_eq!(saved.display_command(), "https://agents.example/api/acp");
        assert_eq!(
            saved.default_config_options.get("model"),
            Some(&serde_json::json!("opus"))
        );
        for (account, value) in [
            ("agent/edit-remote/token", "tok-edit"),
            ("agent/edit-remote/header/X-Api-Key", "hdr-edit"),
        ] {
            assert_eq!(
                secrets::store().get(account).unwrap().as_deref(),
                Some(value)
            );
        }

        // Deleting the profile being edited leaves the editor.
        s.open_agent_profile_editor("edit-remote");
        s.remove_agent_profile("edit-remote");
        assert_eq!(s.agents_modal.editing_id, None);
        assert_eq!(s.agents_modal.name.text, "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
