//! Background `smol` runtime bridging `agentpool-core` ACP v2 workers, registry fetches,
//! file/git scanners, and `WorkspaceMcpServer` actions to Rune's UI thread via `Waker`.
//!
//! All keyring I/O runs on the [`SecretsWorker`] thread (design: `agentpool_core::secrets`):
//! requests to an ACP worker pass a forwarder that fills in their keyring references first,
//! and planned writes report back as [`UiInboxEvent::SecretsWritten`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use agentpool_core::{
    delegation::ConnectionId,
    events::coalesce_agent_events,
    file_preview::load_file_preview,
    notifications::send_desktop_notification,
    persistence::{write_atomic, write_json_pretty_atomic},
    secrets::{self, SecretStore, SecretWrites, SecretsWorker, WriteResult},
    services::{
        agent::{
            AgentEvent, AgentRequest, RegistryIndex, default_cache_dir, ensure_cached_icons,
            fetch_registry, run_acp_worker_with_workspace_mcp,
        },
        workspace_mcp::{WorkspaceMcpAction, WorkspaceMcpServer},
    },
    settings::{AppSettings, SpeechSettings},
    speech::{
        SPEECH_CHANNELS, SPEECH_SAMPLE_RATE, encode_wav_pcm16, save_voice_clip_wav,
        transcribe_openai_compatible, voice_clip_temp_dir,
    },
    thread::{
        GitChangesSnapshot, LocalSkill, MAX_WORKSPACE_FILES, load_git_changes, scan_local_skills,
        scan_workspace_files,
    },
};
use async_channel::{Receiver, Sender, unbounded};
use mcp_registry::{ListServersParams, McpRegistryClient, ServerResponse};
use rune::Waker;

use crate::speech::MicRecorder;

/// Outcome of a completed voice dictation / audio clip recording.
pub enum SpeechOutcome {
    Transcript(String),
    AudioClip(PathBuf),
}

/// Maximum number of queued ACP events coalesced into a single Rune frame wake.
const MAX_EVENT_BATCH: usize = 64;

/// Bounded capacity of the worker → UI inbox channel (applies async backpressure when the UI lags).
pub const UI_INBOX_CAPACITY: usize = 256;

/// Messages delivered from background tasks to Rune's `AppState::poll`.
pub enum UiInboxEvent {
    AgentBatch {
        conn_id: ConnectionId,
        events: Vec<AgentEvent>,
    },
    WorkspaceMcpAction(WorkspaceMcpAction),
    WorkspaceFilesScanned {
        conn_id: ConnectionId,
        cwd: PathBuf,
        files: Vec<String>,
        skills: Vec<LocalSkill>,
    },
    AcpRegistryLoaded(Result<(RegistryIndex, BTreeMap<String, PathBuf>), String>),
    McpRegistryLoaded {
        generation: u64,
        append: bool,
        result: Result<(Vec<ServerResponse>, Option<String>), String>,
    },
    GitChangesLoaded {
        cwd: PathBuf,
        snapshot: GitChangesSnapshot,
    },
    FilePreviewLoaded {
        path: PathBuf,
        result: Result<(String, bool), String>,
    },
    ExportFinished(Result<PathBuf, String>),
    SpeechFinished(Result<SpeechOutcome, String>),
    /// Background audio playback for an inline assistant audio clip finished naturally.
    AudioPlaybackFinished(u64),
    /// Outcome of [`WorkerRuntime::write_secrets`], to settle into settings / profiles.
    SecretsWritten(Vec<WriteResult>),
}

/// Handle to the background `smol` executor shared across all connections and async I/O.
#[derive(Clone)]
pub struct WorkerRuntime {
    executor: Arc<smol::Executor<'static>>,
    inbox_tx: Sender<UiInboxEvent>,
    waker: Waker,
    settings_save_gen: Arc<AtomicU64>,
    settings_flushed_gen: Arc<AtomicU64>,
    settings_save_lock: Arc<std::sync::Mutex<()>>,
    secrets: SecretsWorker,
}

impl WorkerRuntime {
    pub fn start(inbox_tx: Sender<UiInboxEvent>, waker: Waker) -> Self {
        Self::start_with_secret_store(inbox_tx, waker, secrets::store())
    }

    /// [`start`](Self::start) with the secrets worker using `store` (tests).
    pub fn start_with_secret_store(
        inbox_tx: Sender<UiInboxEvent>,
        waker: Waker,
        store: Arc<dyn SecretStore>,
    ) -> Self {
        let executor = Arc::new(smol::Executor::new());
        // Spawn a small dedicated worker pool (2 threads) for ACP transports and async I/O.
        for idx in 0..2 {
            let ex = executor.clone();
            let _ = std::thread::Builder::new()
                .name(format!("agentpool-worker-{idx}"))
                .spawn(move || {
                    smol::block_on(ex.run(std::future::pending::<()>()));
                });
        }
        Self {
            executor,
            inbox_tx,
            waker,
            settings_save_gen: Arc::new(AtomicU64::new(0)),
            settings_flushed_gen: Arc::new(AtomicU64::new(0)),
            settings_save_lock: Arc::new(std::sync::Mutex::new(())),
            secrets: SecretsWorker::start(store),
        }
    }

    async fn send_and_wake(inbox_tx: &Sender<UiInboxEvent>, waker: &Waker, ev: UiInboxEvent) {
        if inbox_tx.send(ev).await.is_ok() {
            waker();
        }
    }

    /// Requests sent to the returned sender come out of the receiver with their keyring
    /// references (`SessionSetupOptions::secret_refs`) filled in by the secrets worker, in
    /// the order they were sent: one waiting for the keyring holds back the ones after it.
    pub fn spawn_secret_forwarder(&self) -> (Sender<AgentRequest>, Receiver<AgentRequest>) {
        let (ui_tx, ui_rx) = unbounded::<AgentRequest>();
        let (request_tx, request_rx) = unbounded::<AgentRequest>();
        let secrets_worker = self.secrets.clone();
        self.executor
            .spawn(async move {
                while let Ok(mut req) = ui_rx.recv().await {
                    if secrets::has_secret_refs(&req) {
                        req = secrets_worker.resolve_request(req).await;
                    }
                    if request_tx.send(req).await.is_err() {
                        break;
                    }
                }
            })
            .detach();
        (ui_tx, request_rx)
    }

    /// Spawn an independent ACP v2 worker + coalesced incoming event forwarder. Requests go
    /// through [`spawn_secret_forwarder`](Self::spawn_secret_forwarder) first.
    pub fn spawn_connection(
        &self,
        conn_id: ConnectionId,
        workspace_mcp: Option<WorkspaceMcpServer>,
    ) -> Sender<AgentRequest> {
        let (ui_tx, request_rx) = self.spawn_secret_forwarder();
        let (event_tx, event_rx) = unbounded::<AgentEvent>();

        self.executor
            .spawn(run_acp_worker_with_workspace_mcp(
                request_rx,
                event_tx,
                workspace_mcp,
            ))
            .detach();

        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                while let Ok(first) = event_rx.recv().await {
                    let mut batch = Vec::with_capacity(8);
                    batch.push(first);
                    while batch.len() < MAX_EVENT_BATCH {
                        match event_rx.try_recv() {
                            Ok(ev) => batch.push(ev),
                            Err(_) => break,
                        }
                    }
                    coalesce_agent_events(&mut batch);
                    if inbox_tx
                        .send(UiInboxEvent::AgentBatch {
                            conn_id,
                            events: batch,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    waker();
                }
            })
            .detach();

        ui_tx
    }

    /// Run planned keyring writes on the secrets worker. Queued right away, so requests sent
    /// afterwards see them; the results come back as [`UiInboxEvent::SecretsWritten`].
    pub fn write_secrets(&self, writes: SecretWrites) {
        if writes.is_empty() {
            return;
        }
        let results = self.secrets.write(writes);
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                let results = results.await;
                if !results.is_empty() {
                    Self::send_and_wake(&inbox_tx, &waker, UiInboxEvent::SecretsWritten(results))
                        .await;
                }
            })
            .detach();
    }

    /// Forward `WorkspaceMcpAction` messages from the built-in MCP server into the UI inbox.
    pub fn bridge_workspace_mcp(&self, rx: Receiver<WorkspaceMcpAction>) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                while let Ok(action) = rx.recv().await {
                    if inbox_tx
                        .send(UiInboxEvent::WorkspaceMcpAction(action))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    waker();
                }
            })
            .detach();
    }

    /// Persist `settings.json` off-thread, skipping superseded snapshots.
    pub fn persist_settings(&self, path: PathBuf, data: AppSettings) {
        let my_gen = self.settings_save_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let latest_gen = self.settings_save_gen.clone();
        let flushed_gen = self.settings_flushed_gen.clone();
        let lock = self.settings_save_lock.clone();
        self.executor
            .spawn(async move {
                let _ = smol::unblock(move || {
                    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if latest_gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    if let Err(err) = write_json_pretty_atomic(&path, &data) {
                        tracing::warn!("Failed to persist settings `{}`: {err}", path.display());
                    } else {
                        flushed_gen.fetch_max(my_gen, Ordering::SeqCst);
                    }
                })
                .await;
            })
            .detach();
    }

    /// Synchronously flush any pending off-thread `settings.json` write before shutdown.
    pub fn flush_settings_sync(&self, path: &Path, data: &AppSettings) {
        let target = self.settings_save_gen.load(Ordering::SeqCst);
        if target == 0 || self.settings_flushed_gen.load(Ordering::SeqCst) >= target {
            return;
        }
        let _guard = self
            .settings_save_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let latest = self.settings_save_gen.load(Ordering::SeqCst);
        if self.settings_flushed_gen.load(Ordering::SeqCst) >= latest {
            return;
        }
        let flush_gen = self.settings_save_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if let Err(err) = write_json_pretty_atomic(path, data) {
            tracing::warn!(
                "Failed to flush settings `{}` on exit: {err}",
                path.display()
            );
        } else {
            self.settings_flushed_gen
                .fetch_max(flush_gen, Ordering::SeqCst);
        }
    }

    /// Scan workspace files and local `.agents/skills` / `.claude/skills` off-thread.
    pub fn scan_workspace(&self, conn_id: ConnectionId, cwd: PathBuf) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                let cwd_bg = cwd.clone();
                let (files, skills) = smol::unblock(move || {
                    let files = scan_workspace_files(&cwd_bg, MAX_WORKSPACE_FILES);
                    let skills = scan_local_skills(&cwd_bg);
                    (files, skills)
                })
                .await;
                Self::send_and_wake(
                    &inbox_tx,
                    &waker,
                    UiInboxEvent::WorkspaceFilesScanned {
                        conn_id,
                        cwd,
                        files,
                        skills,
                    },
                )
                .await;
            })
            .detach();
    }

    /// Fetch the Official ACP Registry index + cached icons off-thread.
    pub fn fetch_acp_registry(&self, force_refresh: bool) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                let result = smol::unblock(move || {
                    let cache_dir = default_cache_dir();
                    let index = fetch_registry(&cache_dir, force_refresh)?;
                    let icons = ensure_cached_icons(&cache_dir, &index.agents);
                    Ok::<_, anyhow::Error>((index, icons))
                })
                .await
                .map_err(|e| e.to_string());
                Self::send_and_wake(&inbox_tx, &waker, UiInboxEvent::AcpRegistryLoaded(result))
                    .await;
            })
            .detach();
    }

    /// Query the Official MCP Registry off-thread.
    pub fn fetch_mcp_registry(
        &self,
        generation: u64,
        query: String,
        cursor: Option<String>,
        append: bool,
    ) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                let result = smol::unblock(move || {
                    let client = McpRegistryClient::new();
                    let mut params = ListServersParams::latest().with_limit(30);
                    if !query.is_empty() {
                        params = params.with_search(query);
                    }
                    if let Some(c) = cursor {
                        params = params.with_cursor(c);
                    }
                    let resp = client.list_servers(&params)?;
                    Ok::<_, anyhow::Error>((resp.servers, resp.metadata.next_cursor))
                })
                .await
                .map_err(|e| e.to_string());
                Self::send_and_wake(
                    &inbox_tx,
                    &waker,
                    UiInboxEvent::McpRegistryLoaded {
                        generation,
                        append,
                        result,
                    },
                )
                .await;
            })
            .detach();
    }

    /// Load git status + diffs for `cwd` off-thread.
    pub fn load_git_changes(&self, cwd: PathBuf) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                let cwd_bg = cwd.clone();
                let snapshot = smol::unblock(move || load_git_changes(&cwd_bg)).await;
                Self::send_and_wake(
                    &inbox_tx,
                    &waker,
                    UiInboxEvent::GitChangesLoaded { cwd, snapshot },
                )
                .await;
            })
            .detach();
    }

    /// Read a bounded file preview off-thread.
    pub fn load_file_preview(&self, path: PathBuf) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                let p_bg = path.clone();
                let result = smol::unblock(move || load_file_preview(&p_bg)).await;
                Self::send_and_wake(
                    &inbox_tx,
                    &waker,
                    UiInboxEvent::FilePreviewLoaded { path, result },
                )
                .await;
            })
            .detach();
    }

    /// Write an exported transcript file off-thread.
    pub fn write_export(&self, path: PathBuf, content: String) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        self.executor
            .spawn(async move {
                let dest = path.clone();
                let result =
                    smol::unblock(move || write_atomic(&dest, content.as_bytes()).map(|()| dest))
                        .await
                        .map_err(|e| e.to_string());
                Self::send_and_wake(&inbox_tx, &waker, UiInboxEvent::ExportFinished(result)).await;
            })
            .detach();
    }

    /// Stop a live `MicRecorder`, encode 16 kHz PCM16 WAV, and transcribe (or save clip) off-thread.
    pub fn finish_voice_recording(
        &self,
        recorder: MicRecorder,
        settings: SpeechSettings,
        attach_as_audio: bool,
    ) {
        let inbox_tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        // Queued now: a key saved just before is already in the keyring when this runs.
        let settings = (!attach_as_audio).then(|| self.secrets.resolve_speech(settings));
        self.executor
            .spawn(async move {
                let settings = match settings {
                    Some(settings) => settings.await,
                    None => SpeechSettings::default(),
                };
                let result = smol::unblock(move || -> Result<SpeechOutcome, String> {
                    let samples = recorder.stop()?;
                    if samples.is_empty() {
                        return Err("No audio captured from microphone.".into());
                    }
                    let wav = encode_wav_pcm16(&samples, SPEECH_SAMPLE_RATE, SPEECH_CHANNELS);
                    if attach_as_audio {
                        let path = save_voice_clip_wav(&voice_clip_temp_dir(), &wav)
                            .map_err(|e| e.to_string())?;
                        Ok(SpeechOutcome::AudioClip(path))
                    } else {
                        let text = transcribe_openai_compatible(&settings, &wav)
                            .map_err(|e| e.to_string())?;
                        Ok(SpeechOutcome::Transcript(text))
                    }
                })
                .await;
                Self::send_and_wake(&inbox_tx, &waker, UiInboxEvent::SpeechFinished(result)).await;
            })
            .detach();
    }

    /// Dispatch a best-effort desktop OS notification off-thread.
    pub fn notify_desktop(&self, title: String, body: String) {
        self.executor
            .spawn(send_desktop_notification(title, body))
            .detach();
    }
}
