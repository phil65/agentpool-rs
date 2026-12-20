//! GPUI-free official ACP Agent Registry client, local cache, and binary installer.
//!
//! Fetches and caches `https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`,
//! resolves platform-appropriate `distribution` entries (`binary`, `npx`, `uvx`), verifies
//! optional SHA-256 checksums, and safely extracts downloaded archives into the local cache.

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::profiles::{AgentLaunchTarget, is_command_available_in};

/// Official ACP Agent Registry CDN endpoint.
pub const ACP_REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// How long a cached `registry.json` remains fresh before automatic re-fetch (3 hours).
const REGISTRY_CACHE_TTL_SECS: u64 = 3 * 60 * 60;

/// Maximum binary archive download size (256 MiB).
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum total extracted bytes across all entries in a single archive (512 MiB).
/// Protects against zip/gzip decompression bombs.
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum registry index JSON size (16 MiB).
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum registry agent icon download size (2 MiB).
const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;

/// Bounded concurrency when downloading uncached registry icons.
const ICON_DOWNLOAD_CONCURRENCY: usize = 4;

/// Shared monotonic counter for unique process-local temp/staging paths (`.tmp.<pid>.<seq>`).
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(dir: &Path, prefix: &str) -> PathBuf {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{prefix}.tmp.{}.{seq}", std::process::id()))
}

fn replace_file(tmp_path: &Path, dest: &Path) -> std::io::Result<()> {
    match std::fs::rename(tmp_path, dest) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) if dest.exists() => {
            std::fs::remove_file(dest)?;
            std::fs::rename(tmp_path, dest)
        }
        Err(err) => Err(err),
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct TempDirGuard {
    path: PathBuf,
    active: bool,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Root document of the official ACP Agent Registry (`registry.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryIndex {
    pub version: String,
    #[serde(default)]
    pub agents: Vec<RegistryAgent>,
}

/// A single agent entry published in the ACP Agent Registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryAgent {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub distribution: RegistryDistribution,
}

/// Available distribution methods for a [`RegistryAgent`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryDistribution {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub binary: BTreeMap<String, BinaryDistribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npx: Option<PackageDistribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uvx: Option<PackageDistribution>,
}

/// Pre-built platform archive distribution (`tar.gz` / `tgz` / `zip`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryDistribution {
    pub archive: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Package-runner distribution (`npx` or `uvx`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageDistribution {
    pub package: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// Package runner a registry agent is launched through when there is no binary for the
/// current platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageRunner {
    /// `npx` (ships with Node.js / npm).
    Npx,
    /// `uvx` (ships with uv).
    Uvx,
}

impl PackageRunner {
    /// The executable that must be on `PATH`.
    pub fn program(self) -> &'static str {
        match self {
            Self::Npx => "npx",
            Self::Uvx => "uvx",
        }
    }

    /// What to install, e.g. for a "Needs ..." badge.
    pub fn toolchain(self) -> &'static str {
        match self {
            Self::Npx => "Node.js",
            Self::Uvx => "uv",
        }
    }

    /// Where to get the toolchain.
    pub fn install_url(self) -> &'static str {
        match self {
            Self::Npx => "https://nodejs.org/",
            Self::Uvx => "https://docs.astral.sh/uv/getting-started/installation/",
        }
    }

    /// Explanation shown when the runner is missing.
    pub fn missing_message(self, agent_name: &str) -> String {
        format!(
            "{agent_name} runs through `{program}`, which was not found on PATH. Install \
             {toolchain} ({url}), which provides `{program}`, then reconnect. If it is \
             installed, this app may have been started with a different PATH than your shell \
             (e.g. from a desktop launcher).",
            program = self.program(),
            toolchain = self.toolchain(),
            url = self.install_url(),
        )
    }
}

impl RegistryAgent {
    /// The package runner this agent is launched through on `platform`, following the
    /// resolution order of [`resolve_registry_agent`] (a binary for the platform wins).
    pub fn package_runner(&self, platform: &str) -> Option<PackageRunner> {
        match self.distribution_badges(platform).first().copied() {
            Some("npx") => Some(PackageRunner::Npx),
            Some("uvx") => Some(PackageRunner::Uvx),
            _ => None,
        }
    }

    /// The package runner this agent needs on `platform` but which is missing from
    /// `path_env` (the `PATH` value to search).
    pub fn missing_package_runner_in(
        &self,
        platform: &str,
        path_env: Option<&std::ffi::OsStr>,
    ) -> Option<PackageRunner> {
        self.package_runner(platform)
            .filter(|runner| !is_command_available_in(Path::new(runner.program()), path_env))
    }

    /// [`Self::missing_package_runner_in`] against this process's `PATH`.
    pub fn missing_package_runner(&self, platform: &str) -> Option<PackageRunner> {
        let path_env = std::env::var_os("PATH");
        self.missing_package_runner_in(platform, path_env.as_deref())
    }

    /// Available distribution kinds supported on `platform` (in resolution priority order).
    pub fn distribution_badges(&self, platform: &str) -> Vec<&'static str> {
        let mut badges = Vec::new();
        if self.distribution.binary.contains_key(platform) {
            badges.push("binary");
        }
        if self.distribution.npx.is_some() {
            badges.push("npx");
        }
        if self.distribution.uvx.is_some() {
            badges.push("uvx");
        }
        badges
    }

    /// Whether this agent has at least one runnable distribution on `platform`.
    pub fn is_supported_on(&self, platform: &str) -> bool {
        !self.distribution_badges(platform).is_empty()
    }

    /// Best external URL for documentation/homepage links.
    pub fn primary_url(&self) -> Option<&str> {
        self.website.as_deref().or(self.repository.as_deref())
    }

    /// Case-insensitive substring filter for registry browsing.
    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        self.id.to_ascii_lowercase().contains(&q)
            || self.name.to_ascii_lowercase().contains(&q)
            || self.description.to_ascii_lowercase().contains(&q)
            || self
                .license
                .as_deref()
                .is_some_and(|l| l.to_ascii_lowercase().contains(&q))
            || self
                .authors
                .iter()
                .any(|a| a.to_ascii_lowercase().contains(&q))
    }
}

/// Current host platform key matching the ACP Registry schema
/// (e.g. `linux-x86_64`, `darwin-aarch64`, `windows-x86_64`).
pub fn current_platform_key() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = std::env::consts::ARCH;
    format!("{os}-{arch}")
}

/// Platform-appropriate local cache directory for ACP Registry data & binaries.
pub fn default_cache_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("agentpool-rs")
                .join("registry");
        }
    }

    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local_app_data)
                .join("agentpool-rs")
                .join("registry");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("agentpool-rs").join("registry");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".cache")
                .join("agentpool-rs")
                .join("registry");
        }
    }

    std::env::temp_dir().join("agentpool-rs-registry")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedRegistryFile {
    fetched_at_unix: u64,
    index: RegistryIndex,
}

fn cache_file_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("registry_cache.json")
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cache_envelope(cache_dir: &Path) -> Option<CachedRegistryFile> {
    let raw = std::fs::read_to_string(cache_file_path(cache_dir)).ok()?;
    serde_json::from_str::<CachedRegistryFile>(&raw).ok()
}

fn write_cache_envelope(cache_dir: &Path, index: &RegistryIndex) -> Result<()> {
    std::fs::create_dir_all(cache_dir)?;
    let envelope = CachedRegistryFile {
        fetched_at_unix: unix_now_secs(),
        index: index.clone(),
    };
    let json = serde_json::to_string_pretty(&envelope)?;
    let path = cache_file_path(cache_dir);
    let tmp_path = unique_temp_path(cache_dir, "registry_cache.json");
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(json.as_bytes())?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = replace_file(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// Fetch the official ACP Agent Registry, honoring the local 3-hour cache unless `force_refresh`
/// is set. Falls back to stale cached data when offline and `!force_refresh`.
pub fn fetch_registry(cache_dir: &Path, force_refresh: bool) -> Result<RegistryIndex> {
    fetch_registry_with(cache_dir, force_refresh, || {
        download_index_http(ACP_REGISTRY_URL)
    })
}

fn fetch_registry_with<F>(
    cache_dir: &Path,
    force_refresh: bool,
    fetcher: F,
) -> Result<RegistryIndex>
where
    F: FnOnce() -> Result<RegistryIndex>,
{
    let cached = read_cache_envelope(cache_dir);
    if !force_refresh
        && let Some(ref env) = cached
        && unix_now_secs().saturating_sub(env.fetched_at_unix) < REGISTRY_CACHE_TTL_SECS
    {
        return Ok(env.index.clone());
    }

    match fetcher() {
        Ok(index) => {
            if let Err(err) = write_cache_envelope(cache_dir, &index) {
                tracing::warn!("Failed to write ACP registry cache: {err}");
            }
            Ok(index)
        }
        Err(err) => {
            if !force_refresh && let Some(env) = cached {
                tracing::warn!(
                    "Failed to refresh ACP registry ({err}); falling back to cached copy"
                );
                return Ok(env.index);
            }
            Err(err)
        }
    }
}

fn http_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .build()
        .new_agent()
}

fn icon_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_recv_response(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .new_agent()
}

fn download_index_http(url: &str) -> Result<RegistryIndex> {
    let agent = http_agent(20);
    let mut response = agent
        .get(url)
        .call()
        .with_context(|| format!("Failed to fetch ACP Registry from {url}"))?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_INDEX_BYTES)
        .read_to_vec()
        .context("Failed to read ACP Registry response body")?;
    let index: RegistryIndex =
        serde_json::from_slice(&bytes).context("Failed to parse ACP Registry JSON")?;
    Ok(index)
}

/// Stream bytes from `reader` directly into `dest_file` while incrementally computing
/// SHA-256 and enforcing `max_bytes`.
fn stream_to_file_and_sha256<R: Read>(
    reader: &mut R,
    dest_file: &mut std::fs::File,
    max_bytes: u64,
    source_label: &str,
) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;

    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("Failed to read archive payload from {source_label}"))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            bail!(
                "Archive payload from `{source_label}` exceeds maximum allowed size ({max_bytes} bytes)"
            );
        }
        hasher.update(&buf[..n]);
        dest_file
            .write_all(&buf[..n])
            .with_context(|| format!("Failed to write archive payload from {source_label}"))?;
    }

    dest_file.flush()?;
    Ok(digest_to_hex(hasher.finalize()))
}

fn download_archive_to_file_http(url: &str, dest_path: &Path) -> Result<String> {
    let agent = http_agent(120);
    let mut response = agent
        .get(url)
        .call()
        .with_context(|| format!("Failed to download agent archive from {url}"))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest_path)
        .with_context(|| format!("Failed to create temp archive {}", dest_path.display()))?;
    let mut reader = response.body_mut().as_reader();
    stream_to_file_and_sha256(&mut reader, &mut file, MAX_ARCHIVE_BYTES, url)
}

fn download_icon_http_with_agent(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut response = agent
        .get(url)
        .call()
        .with_context(|| format!("Failed to download agent icon from {url}"))?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_ICON_BYTES)
        .read_to_vec()
        .with_context(|| format!("Failed to read icon payload from {url}"))?;
    Ok(bytes)
}

fn icon_extension(icon_url: &str) -> &'static str {
    let url_path = icon_url
        .split(['?', '#'])
        .next()
        .unwrap_or(icon_url)
        .to_ascii_lowercase();
    if url_path.ends_with(".png") {
        "png"
    } else if url_path.ends_with(".webp") {
        "webp"
    } else if url_path.ends_with(".jpg") || url_path.ends_with(".jpeg") {
        "jpg"
    } else {
        "svg"
    }
}

/// Deterministic local cache path for a registry agent icon under `cache_dir/icons/`.
pub fn cached_icon_path(cache_dir: &Path, agent_id: &str, icon_url: &str) -> PathBuf {
    let safe_id = sanitize_path_segment(agent_id);
    let ext = icon_extension(icon_url);
    cache_dir.join("icons").join(format!("{safe_id}.{ext}"))
}

fn fetch_and_cache_icon_with<F>(
    cache_dir: &Path,
    agent_id: &str,
    icon_url: &str,
    downloader: F,
) -> Result<PathBuf>
where
    F: FnOnce(&str) -> Result<Vec<u8>>,
{
    let path = cached_icon_path(cache_dir, agent_id, icon_url);
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.is_file()
        && meta.len() > 0
    {
        return Ok(path);
    }

    let bytes = downloader(icon_url)?;
    if bytes.is_empty() {
        bail!("Downloaded icon for `{agent_id}` from `{icon_url}` is empty");
    }
    if bytes.len() as u64 > MAX_ICON_BYTES {
        bail!(
            "Downloaded icon for `{agent_id}` from `{icon_url}` exceeds {} byte limit",
            MAX_ICON_BYTES
        );
    }

    let icons_dir = cache_dir.join("icons");
    std::fs::create_dir_all(&icons_dir)?;

    let safe_id = sanitize_path_segment(agent_id);
    let tmp_path = unique_temp_path(&icons_dir, &safe_id);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(&bytes)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = replace_file(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    Ok(path)
}

/// Fetch or reuse locally cached icons for all registry agents advertising an `icon` URL.
///
/// Reuses a single `ureq::Agent` connection pool with bounded concurrency. Failures for
/// individual agents are logged at `debug` level and skipped so a broken icon URL never
/// blocks the registry UI.
pub fn ensure_cached_icons(
    cache_dir: &Path,
    agents: &[RegistryAgent],
) -> BTreeMap<String, PathBuf> {
    let agent = icon_http_agent();
    ensure_cached_icons_with(cache_dir, agents, |url| {
        download_icon_http_with_agent(&agent, url)
    })
}

fn ensure_cached_icons_with<F>(
    cache_dir: &Path,
    agents: &[RegistryAgent],
    downloader: F,
) -> BTreeMap<String, PathBuf>
where
    F: Fn(&str) -> Result<Vec<u8>> + Sync,
{
    let mut icons = BTreeMap::new();
    let mut pending: Vec<(&str, &str)> = Vec::new();

    for agent in agents {
        let Some(icon_url) = agent
            .icon
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            continue;
        };
        let path = cached_icon_path(cache_dir, &agent.id, icon_url);
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && meta.len() > 0
        {
            icons.insert(agent.id.clone(), path);
        } else {
            pending.push((agent.id.as_str(), icon_url));
        }
    }

    if pending.is_empty() {
        return icons;
    }

    let worker_count = pending.len().min(ICON_DOWNLOAD_CONCURRENCY);
    if worker_count <= 1 {
        for (agent_id, icon_url) in pending {
            match fetch_and_cache_icon_with(cache_dir, agent_id, icon_url, |url| downloader(url)) {
                Ok(path) => {
                    icons.insert(agent_id.to_string(), path);
                }
                Err(err) => {
                    tracing::debug!(
                        "Failed to cache icon for registry agent `{agent_id}` ({icon_url}): {err}"
                    );
                }
            }
        }
        return icons;
    }

    let next_idx = AtomicUsize::new(0);
    let pending_ref = &pending;
    let downloader_ref = &downloader;
    let next_idx_ref = &next_idx;

    let batches: Vec<Vec<(String, PathBuf)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = next_idx_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(&(agent_id, icon_url)) = pending_ref.get(idx) else {
                        break;
                    };
                    match fetch_and_cache_icon_with(cache_dir, agent_id, icon_url, |url| {
                        downloader_ref(url)
                    }) {
                        Ok(path) => local.push((agent_id.to_string(), path)),
                        Err(err) => {
                            tracing::debug!(
                                "Failed to cache icon for registry agent `{agent_id}` ({icon_url}): {err}"
                            );
                        }
                    }
                }
                local
            }));
        }
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    for batch in batches {
        for (id, path) in batch {
            icons.insert(id, path);
        }
    }
    icons
}

/// Resolve a [`RegistryAgent`] into a concrete [`AgentLaunchTarget::Profile`], downloading and
/// extracting a platform binary archive (with SHA-256 verification) if needed.
///
/// Resolution priority:
/// 1. `distribution.binary[platform]`
/// 2. `distribution.npx`
/// 3. `distribution.uvx`
pub fn resolve_registry_agent(
    agent: &RegistryAgent,
    env_overrides: &BTreeMap<String, String>,
    cache_dir: &Path,
    platform: &str,
) -> Result<AgentLaunchTarget> {
    resolve_registry_agent_streaming_with(
        agent,
        env_overrides,
        cache_dir,
        platform,
        download_archive_to_file_http,
    )
}

#[cfg(test)]
fn resolve_registry_agent_with<F>(
    agent: &RegistryAgent,
    env_overrides: &BTreeMap<String, String>,
    cache_dir: &Path,
    platform: &str,
    downloader: F,
) -> Result<AgentLaunchTarget>
where
    F: FnOnce(&str) -> Result<Vec<u8>>,
{
    resolve_registry_agent_streaming_with(
        agent,
        env_overrides,
        cache_dir,
        platform,
        move |url, dest_path| {
            let bytes = downloader(url)?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest_path)
                .with_context(|| {
                    format!("Failed to create temp archive {}", dest_path.display())
                })?;
            let mut cursor = std::io::Cursor::new(bytes);
            stream_to_file_and_sha256(&mut cursor, &mut file, MAX_ARCHIVE_BYTES, url)
        },
    )
}

fn resolve_registry_agent_streaming_with<F>(
    agent: &RegistryAgent,
    env_overrides: &BTreeMap<String, String>,
    cache_dir: &Path,
    platform: &str,
    downloader: F,
) -> Result<AgentLaunchTarget>
where
    F: FnOnce(&str, &Path) -> Result<String>,
{
    if let Some(bin) = agent.distribution.binary.get(platform) {
        let cmd_path = ensure_binary_installed(agent, bin, cache_dir, downloader)?;
        let env = merge_env(&bin.env, env_overrides);
        return Ok(AgentLaunchTarget::Profile {
            name: agent.name.clone(),
            command: cmd_path,
            args: bin.args.clone(),
            env,
        });
    }

    if let Some(npx) = &agent.distribution.npx {
        let mut args = Vec::with_capacity(2 + npx.args.len());
        args.push("-y".to_string());
        args.push(npx.package.clone());
        args.extend(npx.args.iter().cloned());
        let env = merge_env(&npx.env, env_overrides);
        return Ok(AgentLaunchTarget::Profile {
            name: agent.name.clone(),
            command: PathBuf::from("npx"),
            args,
            env,
        });
    }

    if let Some(uvx) = &agent.distribution.uvx {
        let mut args = Vec::with_capacity(1 + uvx.args.len());
        args.push(uvx.package.clone());
        args.extend(uvx.args.iter().cloned());
        let env = merge_env(&uvx.env, env_overrides);
        return Ok(AgentLaunchTarget::Profile {
            name: agent.name.clone(),
            command: PathBuf::from("uvx"),
            args,
            env,
        });
    }

    let available: Vec<&str> = agent
        .distribution
        .binary
        .keys()
        .map(String::as_str)
        .collect();
    bail!(
        "Registry agent `{}` ({}) has no compatible distribution for platform `{platform}` (available binaries: {})",
        agent.name,
        agent.id,
        if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        }
    );
}

fn merge_env(
    base: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = base.clone();
    for (k, v) in overrides {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

fn sanitize_path_segment(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "unknown".to_string()
    } else {
        cleaned
    }
}

/// Validate a relative path from an archive or `cmd` field so it cannot escape `base_dir`.
fn safe_relative_path(raw: &str) -> Result<PathBuf> {
    let mut rel = PathBuf::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => rel.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Unsafe path `{raw}`: path traversal or absolute paths are not allowed");
            }
        }
    }
    if rel.as_os_str().is_empty() {
        bail!("Empty relative path `{raw}`");
    }
    Ok(rel)
}

fn binary_agent_dir(cache_dir: &Path, agent_id: &str) -> PathBuf {
    cache_dir
        .join("binaries")
        .join(sanitize_path_segment(agent_id))
}

/// Installation directory for a specific cached version of a registry agent binary.
pub fn binary_install_dir(cache_dir: &Path, agent_id: &str, version: &str) -> PathBuf {
    binary_agent_dir(cache_dir, agent_id).join(sanitize_path_segment(version))
}

/// Returns `true` if `agent` has a binary distribution for `platform`, its `.installed` marker
/// exists, and its resolved `cmd` path exists on disk.
pub fn is_binary_cached(cache_dir: &Path, agent: &RegistryAgent, platform: &str) -> bool {
    let Some(bin) = agent.distribution.binary.get(platform) else {
        return false;
    };
    let Ok(rel_cmd) = safe_relative_path(&bin.cmd) else {
        return false;
    };
    let version_dir = binary_install_dir(cache_dir, &agent.id, &agent.version);
    version_dir.join(".installed").is_file() && version_dir.join(rel_cmd).exists()
}

/// Recursively sum file sizes (in bytes) under `cache_dir/binaries/<sanitized_id>`.
/// Returns `0` if the directory is not present.
pub fn cached_binary_size_bytes(cache_dir: &Path, agent_id: &str) -> u64 {
    let dir = binary_agent_dir(cache_dir, agent_id);
    dir_size_bytes(&dir)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        } else if file_type.is_file()
            && let Ok(meta) = entry.metadata()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Remove `cache_dir/binaries/<sanitized_id>` if present.
///
/// Returns `Ok(true)` if anything was deleted, or `Ok(false)` if already absent.
pub fn clear_cached_binaries(cache_dir: &Path, agent_id: &str) -> Result<bool> {
    let _install_lock = InstallLockGuard::acquire(cache_dir, agent_id).ok();
    let dir = binary_agent_dir(cache_dir, agent_id);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to clear cached binaries for `{agent_id}` at {}",
                dir.display()
            )
        }),
    }
}

/// Format a byte count into a compact human-readable string (e.g. `"12.4 MB"`, `"840 KB"`, `"0 B"`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;

    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.0} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Exclusive per-agent install lock backed by OS `File::lock()` (released automatically on drop).
///
/// Stored under `<cache_dir>/locks/<sanitized_id>.lock` so it stays outside
/// `binaries/<sanitized_id>/` and survives `clear_cached_binaries` without unlinking a live lock.
struct InstallLockGuard(std::fs::File);

impl InstallLockGuard {
    fn acquire(cache_dir: &Path, agent_id: &str) -> Result<Self> {
        let locks_dir = cache_dir.join("locks");
        std::fs::create_dir_all(&locks_dir)?;
        let lock_path = locks_dir.join(format!("{}.lock", sanitize_path_segment(agent_id)));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("Failed to open install lock {}", lock_path.display()))?;
        file.lock()
            .with_context(|| format!("Failed to acquire install lock {}", lock_path.display()))?;
        Ok(Self(file))
    }
}

impl Drop for InstallLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Remove older installed version directories under `id_dir` after `keep_dir` is live.
///
/// Only touches directories containing our `.installed` marker so in-flight staging dirs or
/// unrelated files are never disturbed; best-effort so a running old binary on Windows is
/// never disrupted.
fn prune_old_binary_versions(id_dir: &Path, keep_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(id_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_dir {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) && path.join(".installed").is_file() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn ensure_binary_installed<F>(
    agent: &RegistryAgent,
    bin: &BinaryDistribution,
    cache_dir: &Path,
    downloader: F,
) -> Result<PathBuf>
where
    F: FnOnce(&str, &Path) -> Result<String>,
{
    let rel_cmd = safe_relative_path(&bin.cmd)
        .with_context(|| format!("Invalid `cmd` in registry agent `{}`", agent.id))?;
    let id_dir = binary_agent_dir(cache_dir, &agent.id);
    let version_dir = binary_install_dir(cache_dir, &agent.id, &agent.version);
    let marker = version_dir.join(".installed");
    let cmd_path = version_dir.join(&rel_cmd);

    if marker.exists() && cmd_path.exists() {
        ensure_executable(&cmd_path)?;
        return Ok(cmd_path);
    }

    std::fs::create_dir_all(&id_dir)?;
    let _install_lock = InstallLockGuard::acquire(cache_dir, &agent.id)?;

    // Re-check under the lock in case a concurrent process just completed this version.
    if marker.exists() && cmd_path.exists() {
        ensure_executable(&cmd_path)?;
        return Ok(cmd_path);
    }

    let safe_ver = sanitize_path_segment(&agent.version);

    let archive_tmp = unique_temp_path(&id_dir, &format!("archive-{safe_ver}"));
    let archive_guard = TempFileGuard(archive_tmp.clone());

    let actual_sha = downloader(&bin.archive, &archive_tmp)?;
    if let Some(expected_sha) = &bin.sha256 {
        verify_sha256_hex(&actual_sha, expected_sha)?;
    }

    let staging_dir = unique_temp_path(&id_dir, &format!("staging-{safe_ver}"));
    let mut staging_guard = TempDirGuard::new(staging_dir.clone());
    std::fs::create_dir(&staging_dir)?;

    extract_archive_file(
        &bin.archive,
        &archive_tmp,
        &staging_dir,
        MAX_EXTRACTED_BYTES,
    )?;
    drop(archive_guard);

    let staged_cmd = staging_dir.join(&rel_cmd);
    if !staged_cmd.exists() {
        bail!(
            "Extracted archive for `{}` does not contain expected command `{}`",
            agent.id,
            bin.cmd
        );
    }
    ensure_executable(&staged_cmd)?;
    std::fs::write(staging_dir.join(".installed"), &agent.version)?;

    if version_dir.exists() {
        if marker.exists() && cmd_path.exists() {
            ensure_executable(&cmd_path)?;
            return Ok(cmd_path);
        }
        let _ = std::fs::remove_dir_all(&version_dir);
    }

    match std::fs::rename(&staging_dir, &version_dir) {
        Ok(()) => {
            staging_guard.disarm();
        }
        Err(err) => {
            if marker.exists() && cmd_path.exists() {
                ensure_executable(&cmd_path)?;
                return Ok(cmd_path);
            }
            return Err(err.into());
        }
    }

    prune_old_binary_versions(&id_dir, &version_dir);
    Ok(cmd_path)
}

fn digest_to_hex(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    digest_to_hex(Sha256::digest(bytes))
}

fn verify_sha256_hex(actual_hex: &str, expected_hex: &str) -> Result<()> {
    let expected = expected_hex.trim();
    if !actual_hex.eq_ignore_ascii_case(expected) {
        bail!("SHA-256 mismatch: expected `{expected}`, got `{actual_hex}`");
    }
    Ok(())
}

/// Verify that `bytes` matches `expected_hex` (case-insensitive SHA-256).
#[allow(dead_code)] // Public helper verified in tests and available to callers
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<()> {
    verify_sha256_hex(&sha256_hex(bytes), expected_hex)
}

fn read_magic_bytes(path: &Path) -> Result<[u8; 4]> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open archive {}", path.display()))?;
    let mut magic = [0u8; 4];
    let mut filled = 0;
    while filled < magic.len() {
        let n = file.read(&mut magic[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(magic)
}

fn extract_archive_file(
    url: &str,
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
) -> Result<()> {
    let url_path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let magic = read_magic_bytes(archive_path)?;
    let is_zip = url_path.ends_with(".zip") || magic == *b"PK\x03\x04";
    let is_targz = url_path.ends_with(".tar.gz")
        || url_path.ends_with(".tgz")
        || (magic[0] == 0x1f && magic[1] == 0x8b);

    if is_zip {
        extract_zip_file_with_limit(archive_path, dest_dir, max_extracted_bytes)
    } else if is_targz {
        extract_tar_gz_file_with_limit(archive_path, dest_dir, max_extracted_bytes)
    } else {
        bail!("Unsupported archive format for `{url}` (expected .tar.gz, .tgz, or .zip)")
    }
}

fn copy_entry_bounded<R: Read>(
    reader: &mut R,
    dest: &mut std::fs::File,
    extracted_so_far: &mut u64,
    max_extracted_bytes: u64,
    entry_name: &str,
) -> Result<()> {
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("Failed to read archive entry `{entry_name}`"))?;
        if n == 0 {
            break;
        }
        *extracted_so_far = extracted_so_far.saturating_add(n as u64);
        if *extracted_so_far > max_extracted_bytes {
            bail!(
                "Extracted archive size exceeds maximum allowed limit ({max_extracted_bytes} bytes) while extracting `{entry_name}`"
            );
        }
        dest.write_all(&buf[..n])
            .with_context(|| format!("Failed to write archive entry `{entry_name}`"))?;
    }
    Ok(())
}

fn extract_tar_gz_file_with_limit(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
) -> Result<()> {
    let file = std::fs::File::open(archive_path)
        .with_context(|| format!("Failed to open tar.gz archive {}", archive_path.display()))?;
    let gz = GzDecoder::new(BufReader::new(file));
    let mut archive = tar::Archive::new(gz);
    let mut extracted_so_far: u64 = 0;

    for entry in archive.entries().context("Failed to read tar.gz entries")? {
        let mut entry = entry.context("Failed to read tar.gz entry")?;
        let raw_path = entry
            .path()
            .context("Failed to read tar entry path")?
            .to_string_lossy()
            .to_string();
        if raw_path.is_empty() || raw_path == "." || raw_path == "./" {
            continue;
        }
        let rel = safe_relative_path(&raw_path)?;
        let out_path = dest_dir.join(&rel);

        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else if entry_type.is_file() {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out_file = std::fs::File::create(&out_path)?;
            copy_entry_bounded(
                &mut entry,
                &mut out_file,
                &mut extracted_so_far,
                max_extracted_bytes,
                &raw_path,
            )?;
            #[cfg(unix)]
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode));
            }
        }
    }
    Ok(())
}

fn extract_zip_file_with_limit(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
) -> Result<()> {
    let file = std::fs::File::open(archive_path)
        .with_context(|| format!("Failed to open zip archive {}", archive_path.display()))?;
    let mut archive = zip::ZipArchive::new(file).context("Failed to open zip archive")?;
    let mut extracted_so_far: u64 = 0;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).context("Failed to read zip entry")?;
        let raw_name = entry
            .name()
            .context("Failed to read zip entry name")?
            .into_owned();
        if raw_name.is_empty() || raw_name == "." || raw_name == "./" {
            continue;
        }
        let rel = safe_relative_path(&raw_name)?;
        let out_path = dest_dir.join(&rel);

        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else if entry.is_file() {
            if extracted_so_far.saturating_add(entry.size()) > max_extracted_bytes {
                bail!(
                    "Extracted archive size exceeds maximum allowed limit ({max_extracted_bytes} bytes) while extracting `{raw_name}`"
                );
            }
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out_file = std::fs::File::create(&out_path)?;
            copy_entry_bounded(
                &mut entry,
                &mut out_file,
                &mut extracted_so_far,
                max_extracted_bytes,
                &raw_name,
            )?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode));
            }
        }
    }
    Ok(())
}

fn ensure_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = std::fs::metadata(path)?;
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o755))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Cursor;

    const SAMPLE_REGISTRY_JSON: &str = r#"{
        "version": "1.0.0",
        "agents": [
            {
                "id": "amp-acp",
                "name": "Amp",
                "version": "0.13.0",
                "description": "Amp coding agent over ACP",
                "repository": "https://github.com/sourcegraph/amp-acp",
                "website": "https://ampcode.com",
                "authors": ["Sourcegraph"],
                "license": "Apache-2.0",
                "icon": "https://cdn.agentclientprotocol.com/registry/v1/latest/amp-acp.svg",
                "distribution": {
                    "npx": {
                        "package": "@sourcegraph/amp-acp@0.13.0",
                        "args": ["--stdio"],
                        "env": { "AMP_MODE": "acp", "SHARED": "from-dist" }
                    },
                    "binary": {
                        "linux-x86_64": {
                            "archive": "https://example.com/amp-acp-linux.tar.gz",
                            "cmd": "./amp-acp",
                            "args": ["--acp"],
                            "env": { "BIN_ENV": "1", "SHARED": "from-bin" }
                        }
                    }
                }
            },
            {
                "id": "agentpool",
                "name": "AgentPool",
                "version": "0.5.0",
                "description": "Multi-agent ACP hub",
                "license": "MIT",
                "distribution": {
                    "uvx": {
                        "package": "agentpool",
                        "args": ["serve-acp"]
                    }
                }
            }
        ]
    }"#;

    fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, *name, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, data) in entries {
                writer.start_file(*name, options).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn parses_registry_json_and_filters_entries() {
        let index: RegistryIndex =
            serde_json::from_str(SAMPLE_REGISTRY_JSON).expect("valid registry JSON");
        assert_eq!(index.version, "1.0.0");
        assert_eq!(index.agents.len(), 2);

        let amp = &index.agents[0];
        assert_eq!(
            amp.distribution_badges("linux-x86_64"),
            vec!["binary", "npx"]
        );
        assert_eq!(amp.distribution_badges("darwin-aarch64"), vec!["npx"]);
        assert_eq!(amp.primary_url(), Some("https://ampcode.com"));
        assert!(amp.matches_query("sourcegraph"));
        assert!(amp.matches_query("AMP"));
        assert!(!amp.matches_query("python"));

        let ap = &index.agents[1];
        assert_eq!(ap.distribution_badges("linux-x86_64"), vec!["uvx"]);
        assert!(ap.is_supported_on("windows-x86_64"));
    }

    #[test]
    fn resolves_npx_and_uvx_with_env_override_precedence() {
        let index: RegistryIndex = serde_json::from_str(SAMPLE_REGISTRY_JSON).unwrap();
        let cache_dir =
            std::env::temp_dir().join(format!("chatai-registry-test-pkg-{}", std::process::id()));

        let mut overrides = BTreeMap::new();
        overrides.insert("SHARED".into(), "from-user".into());
        overrides.insert("EXTRA".into(), "ok".into());

        // On darwin-aarch64, amp has no binary so it falls back to npx
        let target = resolve_registry_agent_with(
            &index.agents[0],
            &overrides,
            &cache_dir,
            "darwin-aarch64",
            |_| panic!("should not download binary for npx"),
        )
        .unwrap();
        match target {
            AgentLaunchTarget::Profile {
                name,
                command,
                args,
                env,
            } => {
                assert_eq!(name, "Amp");
                assert_eq!(command, PathBuf::from("npx"));
                assert_eq!(args, vec!["-y", "@sourcegraph/amp-acp@0.13.0", "--stdio"]);
                assert_eq!(env.get("AMP_MODE").map(String::as_str), Some("acp"));
                assert_eq!(env.get("SHARED").map(String::as_str), Some("from-user"));
                assert_eq!(env.get("EXTRA").map(String::as_str), Some("ok"));
            }
            other => panic!("unexpected target: {other:?}"),
        }

        // uvx distribution
        let target = resolve_registry_agent_with(
            &index.agents[1],
            &BTreeMap::new(),
            &cache_dir,
            "linux-x86_64",
            |_| panic!("should not download binary for uvx"),
        )
        .unwrap();
        match target {
            AgentLaunchTarget::Profile { command, args, .. } => {
                assert_eq!(command, PathBuf::from("uvx"));
                assert_eq!(args, vec!["agentpool", "serve-acp"]);
            }
            other => panic!("unexpected target: {other:?}"),
        }
    }

    #[test]
    fn installs_tar_gz_and_zip_binaries_verifies_sha256_and_caches() {
        let cache_dir =
            std::env::temp_dir().join(format!("chatai-registry-test-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);

        let tar_bytes = build_tar_gz(&[("amp-acp", b"#!/bin/sh\necho ok\n")]);
        let tar_sha = sha256_hex(&tar_bytes);

        let mut agent = RegistryAgent {
            id: "amp-acp".into(),
            name: "Amp".into(),
            version: "1.0.0".into(),
            description: String::new(),
            repository: None,
            website: None,
            authors: vec![],
            license: None,
            license_url: None,
            icon: None,
            distribution: RegistryDistribution {
                binary: BTreeMap::from([(
                    "linux-x86_64".to_string(),
                    BinaryDistribution {
                        archive: "https://example.com/amp.tar.gz".into(),
                        cmd: "./amp-acp".into(),
                        args: vec!["--acp".into()],
                        env: BTreeMap::from([("A".into(), "1".into())]),
                        sha256: Some(tar_sha),
                    },
                )]),
                npx: None,
                uvx: None,
            },
        };

        // 1. First resolution downloads, verifies SHA-256, extracts, and marks executable
        let target = resolve_registry_agent_with(
            &agent,
            &BTreeMap::new(),
            &cache_dir,
            "linux-x86_64",
            |_| Ok(tar_bytes.clone()),
        )
        .expect("tar.gz install succeeds");
        let installed_cmd = match target {
            AgentLaunchTarget::Profile { command, args, .. } => {
                assert!(command.exists());
                assert_eq!(args, vec!["--acp"]);
                command
            }
            other => panic!("unexpected target: {other:?}"),
        };

        // 2. Second resolution reuses cache without invoking downloader
        let cached_target = resolve_registry_agent_with(
            &agent,
            &BTreeMap::new(),
            &cache_dir,
            "linux-x86_64",
            |_| panic!("should reuse cached binary"),
        )
        .expect("cached resolution succeeds");
        assert!(matches!(
            cached_target,
            AgentLaunchTarget::Profile { command, .. } if command == installed_cmd
        ));

        // 3. Mismatched SHA-256 is rejected
        agent.version = "1.0.1".into();
        agent
            .distribution
            .binary
            .get_mut("linux-x86_64")
            .unwrap()
            .sha256 =
            Some("0000000000000000000000000000000000000000000000000000000000000000".into());
        let err = resolve_registry_agent_with(
            &agent,
            &BTreeMap::new(),
            &cache_dir,
            "linux-x86_64",
            |_| Ok(tar_bytes.clone()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"));

        // 4. Zip archive extraction works
        let zip_bytes = build_zip(&[("bin/my-agent.exe", b"MZ-fake-exe")]);
        let zip_sha = sha256_hex(&zip_bytes);
        let zip_agent = RegistryAgent {
            id: "win-agent".into(),
            name: "WinAgent".into(),
            version: "2.0.0".into(),
            description: String::new(),
            repository: None,
            website: None,
            authors: vec![],
            license: None,
            license_url: None,
            icon: None,
            distribution: RegistryDistribution {
                binary: BTreeMap::from([(
                    "windows-x86_64".to_string(),
                    BinaryDistribution {
                        archive: "https://example.com/win.zip".into(),
                        cmd: "bin/my-agent.exe".into(),
                        args: vec![],
                        env: BTreeMap::new(),
                        sha256: Some(zip_sha),
                    },
                )]),
                npx: None,
                uvx: None,
            },
        };
        let zip_target = resolve_registry_agent_with(
            &zip_agent,
            &BTreeMap::new(),
            &cache_dir,
            "windows-x86_64",
            |_| Ok(zip_bytes),
        )
        .expect("zip install succeeds");
        assert!(matches!(
            zip_target,
            AgentLaunchTarget::Profile { command, .. } if command.exists()
        ));

        // 5. Path traversal is rejected
        assert!(safe_relative_path("../escape").is_err());
        assert!(safe_relative_path("/etc/passwd").is_err());

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn caches_registry_index_and_falls_back_when_offline() {
        let cache_dir =
            std::env::temp_dir().join(format!("chatai-registry-test-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);

        let sample: RegistryIndex = serde_json::from_str(SAMPLE_REGISTRY_JSON).unwrap();

        // Populate cache
        let loaded = fetch_registry_with(&cache_dir, false, || Ok(sample.clone())).unwrap();
        assert_eq!(loaded.agents.len(), 2);

        // Fresh cache avoids fetcher
        let from_cache =
            fetch_registry_with(&cache_dir, false, || panic!("should read fresh cache")).unwrap();
        assert_eq!(from_cache, sample);

        // Make cache stale -> offline fallback returns stale data when !force_refresh
        let stale = CachedRegistryFile {
            fetched_at_unix: 1,
            index: sample.clone(),
        };
        std::fs::write(
            cache_file_path(&cache_dir),
            serde_json::to_string(&stale).unwrap(),
        )
        .unwrap();
        let fallback = fetch_registry_with(&cache_dir, false, || bail!("offline")).unwrap();
        assert_eq!(fallback, sample);

        // Force refresh surfaces error instead of silently returning stale cache
        assert!(fetch_registry_with(&cache_dir, true, || bail!("offline")).is_err());

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn cached_icon_path_handles_extensions_and_sanitizes_id() {
        let cache_dir = Path::new("/tmp/chatai-registry-icons");

        assert_eq!(
            cached_icon_path(
                cache_dir,
                "amp-acp",
                "https://cdn.agentclientprotocol.com/registry/v1/latest/amp-acp.svg",
            ),
            cache_dir.join("icons").join("amp-acp.svg"),
        );
        assert_eq!(
            cached_icon_path(
                cache_dir,
                "amp-acp",
                "https://cdn.example.com/icons/amp.PNG?v=2#hero",
            ),
            cache_dir.join("icons").join("amp-acp.png"),
        );
        assert_eq!(
            cached_icon_path(
                cache_dir,
                "webp-agent",
                "https://cdn.example.com/logo.webp?token=xyz",
            ),
            cache_dir.join("icons").join("webp-agent.webp"),
        );
        assert_eq!(
            cached_icon_path(
                cache_dir,
                "jpg-agent",
                "https://cdn.example.com/logo.jpg#icon",
            ),
            cache_dir.join("icons").join("jpg-agent.jpg"),
        );
        assert_eq!(
            cached_icon_path(
                cache_dir,
                "org/my agent",
                "https://cdn.example.com/no-extension?format=raw",
            ),
            cache_dir.join("icons").join("org_my_agent.svg"),
        );
    }

    #[test]
    fn caches_and_reuses_agent_icons_atomically() {
        let cache_dir =
            std::env::temp_dir().join(format!("chatai-registry-test-icons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);

        let url = "https://cdn.example.com/icons/amp.svg?v=1";
        let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec();

        // 1. First fetch downloads and writes atomically
        let path = fetch_and_cache_icon_with(&cache_dir, "amp-acp", url, |requested| {
            assert_eq!(requested, url);
            Ok(svg_bytes.clone())
        })
        .expect("icon download should succeed");
        assert_eq!(path, cached_icon_path(&cache_dir, "amp-acp", url));
        assert_eq!(std::fs::read(&path).unwrap(), svg_bytes);

        // Ensure no leftover temporary files remain in cache_dir/icons
        let icon_files: Vec<_> = std::fs::read_dir(cache_dir.join("icons"))
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(icon_files, vec!["amp-acp.svg".to_string()]);

        // 2. Second fetch reuses cached file without calling downloader
        let reused = fetch_and_cache_icon_with(&cache_dir, "amp-acp", url, |_| {
            panic!("should reuse cached icon")
        })
        .expect("cached icon should be reused");
        assert_eq!(reused, path);

        // 3. Empty file on disk is ignored and re-downloaded
        std::fs::write(&path, b"").unwrap();
        let refreshed = fetch_and_cache_icon_with(&cache_dir, "amp-acp", url, |_| {
            Ok(b"<svg>refreshed</svg>".to_vec())
        })
        .expect("empty cached file should be refreshed");
        assert_eq!(std::fs::read(&refreshed).unwrap(), b"<svg>refreshed</svg>");

        // 4. Empty downloaded payload is rejected
        let empty_err = fetch_and_cache_icon_with(
            &cache_dir,
            "empty-agent",
            "https://cdn.example.com/empty.png",
            |_| Ok(Vec::new()),
        );
        assert!(empty_err.is_err());

        // 5. ensure_cached_icons_with downloads valid icons and skips failures/missing icons
        let mut index: RegistryIndex = serde_json::from_str(SAMPLE_REGISTRY_JSON).unwrap();
        index.agents.push(RegistryAgent {
            id: "png-agent".into(),
            name: "PngAgent".into(),
            version: "1.0.0".into(),
            description: String::new(),
            repository: None,
            website: None,
            authors: vec![],
            license: None,
            license_url: None,
            icon: Some("https://cdn.example.com/ok.png".into()),
            distribution: RegistryDistribution::default(),
        });
        index.agents.push(RegistryAgent {
            id: "broken-icon".into(),
            name: "Broken".into(),
            version: "1.0.0".into(),
            description: String::new(),
            repository: None,
            website: None,
            authors: vec![],
            license: None,
            license_url: None,
            icon: Some("https://cdn.example.com/broken.png".into()),
            distribution: RegistryDistribution::default(),
        });

        let cached_map = ensure_cached_icons_with(&cache_dir, &index.agents, |u| {
            if u.contains("broken") {
                bail!("404 not found");
            }
            Ok(b"\x89PNG\r\n\x1a\nfake".to_vec())
        });
        assert_eq!(cached_map.len(), 2);
        assert_eq!(
            cached_map.get("amp-acp"),
            Some(&cached_icon_path(
                &cache_dir,
                "amp-acp",
                "https://cdn.agentclientprotocol.com/registry/v1/latest/amp-acp.svg",
            ))
        );
        assert_eq!(
            cached_map.get("png-agent"),
            Some(&cached_icon_path(
                &cache_dir,
                "png-agent",
                "https://cdn.example.com/ok.png",
            ))
        );
        assert!(!cached_map.contains_key("agentpool"));
        assert!(!cached_map.contains_key("broken-icon"));

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn inspects_sizes_and_clears_cached_binaries() {
        let cache_dir = std::env::temp_dir().join(format!(
            "chatai-registry-test-inspect-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cache_dir);

        let bin_payload: &[u8] = b"#!/bin/sh\necho hello\n";
        let extra_payload: &[u8] = b"auxiliary-runtime-data-payload";
        let tar_bytes =
            build_tar_gz(&[("amp-acp", bin_payload), ("share/data.bin", extra_payload)]);

        let agent = RegistryAgent {
            id: "amp-acp".into(),
            name: "Amp".into(),
            version: "1.2.3".into(),
            description: String::new(),
            repository: None,
            website: None,
            authors: vec![],
            license: None,
            license_url: None,
            icon: None,
            distribution: RegistryDistribution {
                binary: BTreeMap::from([(
                    "linux-x86_64".to_string(),
                    BinaryDistribution {
                        archive: "https://example.com/amp.tar.gz".into(),
                        cmd: "./amp-acp".into(),
                        args: vec![],
                        env: BTreeMap::new(),
                        sha256: None,
                    },
                )]),
                npx: None,
                uvx: None,
            },
        };

        // Before installation
        assert!(!is_binary_cached(&cache_dir, &agent, "linux-x86_64"));
        assert_eq!(cached_binary_size_bytes(&cache_dir, &agent.id), 0);
        assert!(!clear_cached_binaries(&cache_dir, &agent.id).unwrap());

        // Install binary
        let target = resolve_registry_agent_with(
            &agent,
            &BTreeMap::new(),
            &cache_dir,
            "linux-x86_64",
            |_| Ok(tar_bytes.clone()),
        )
        .expect("binary install succeeds");
        let expected_dir = binary_install_dir(&cache_dir, &agent.id, &agent.version);
        match target {
            AgentLaunchTarget::Profile { command, .. } => {
                assert_eq!(command, expected_dir.join("amp-acp"));
            }
            other => panic!("unexpected target: {other:?}"),
        }

        // Cached inspection
        assert!(is_binary_cached(&cache_dir, &agent, "linux-x86_64"));
        assert!(!is_binary_cached(&cache_dir, &agent, "darwin-aarch64"));

        let expected_size = (bin_payload.len() + extra_payload.len() + agent.version.len()) as u64;
        assert_eq!(
            cached_binary_size_bytes(&cache_dir, &agent.id),
            expected_size
        );

        // Clear cached binaries
        assert!(clear_cached_binaries(&cache_dir, &agent.id).unwrap());
        assert!(!is_binary_cached(&cache_dir, &agent, "linux-x86_64"));
        assert_eq!(cached_binary_size_bytes(&cache_dir, &agent.id), 0);
        assert!(!clear_cached_binaries(&cache_dir, &agent.id).unwrap());

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn formats_byte_counts_human_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(840 * 1024), "840 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(13_002_342), "12.4 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn enforces_total_extracted_byte_cap_for_tar_gz_and_zip() {
        let dir =
            std::env::temp_dir().join(format!("chatai-registry-test-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Two entries of 600 bytes each => 1200 bytes total (> 1024 cap, though each entry < 1024)
        let part_a = vec![b'A'; 600];
        let part_b = vec![b'B'; 600];

        let tar_path = dir.join("bomb.tar.gz");
        std::fs::write(
            &tar_path,
            build_tar_gz(&[("a.bin", &part_a), ("b.bin", &part_b)]),
        )
        .unwrap();
        let tar_out_fail = dir.join("tar-fail");
        std::fs::create_dir_all(&tar_out_fail).unwrap();
        let err = extract_tar_gz_file_with_limit(&tar_path, &tar_out_fail, 1024).unwrap_err();
        assert!(
            err.to_string().contains("exceeds maximum allowed limit"),
            "unexpected tar.gz error: {err}"
        );

        let tar_out_ok = dir.join("tar-ok");
        std::fs::create_dir_all(&tar_out_ok).unwrap();
        extract_tar_gz_file_with_limit(&tar_path, &tar_out_ok, 1200).unwrap();
        assert_eq!(std::fs::read(tar_out_ok.join("a.bin")).unwrap().len(), 600);
        assert_eq!(std::fs::read(tar_out_ok.join("b.bin")).unwrap().len(), 600);

        let zip_path = dir.join("bomb.zip");
        std::fs::write(
            &zip_path,
            build_zip(&[("a.bin", &part_a), ("b.bin", &part_b)]),
        )
        .unwrap();
        let zip_out_fail = dir.join("zip-fail");
        std::fs::create_dir_all(&zip_out_fail).unwrap();
        let err = extract_zip_file_with_limit(&zip_path, &zip_out_fail, 1024).unwrap_err();
        assert!(
            err.to_string().contains("exceeds maximum allowed limit"),
            "unexpected zip error: {err}"
        );

        let zip_out_ok = dir.join("zip-ok");
        std::fs::create_dir_all(&zip_out_ok).unwrap();
        extract_zip_file_with_limit(&zip_path, &zip_out_ok, 1200).unwrap();
        assert_eq!(std::fs::read(zip_out_ok.join("a.bin")).unwrap().len(), 600);
        assert_eq!(std::fs::read(zip_out_ok.join("b.bin")).unwrap().len(), 600);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streams_archive_with_size_limit_and_incremental_sha256() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-registry-test-stream-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let payload = vec![0x5Au8; 150_000];
        let expected_sha = sha256_hex(&payload);

        let ok_path = dir.join("ok.bin");
        let mut ok_file = std::fs::File::create(&ok_path).unwrap();
        let mut cursor = Cursor::new(payload.as_slice());
        let actual_sha =
            stream_to_file_and_sha256(&mut cursor, &mut ok_file, 200_000, "test://ok").unwrap();
        assert_eq!(actual_sha, expected_sha);
        assert_eq!(std::fs::read(&ok_path).unwrap().len(), payload.len());

        let fail_path = dir.join("fail.bin");
        let mut fail_file = std::fs::File::create(&fail_path).unwrap();
        let mut cursor = Cursor::new(payload.as_slice());
        let err = stream_to_file_and_sha256(&mut cursor, &mut fail_file, 100_000, "test://big")
            .unwrap_err();
        assert!(err.to_string().contains("exceeds maximum allowed size"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_temp_paths_and_concurrent_installs_never_collide() {
        use std::collections::HashSet;

        let dir = std::env::temp_dir().join(format!(
            "chatai-registry-test-unique-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Unique temp paths across threads never collide
        let generated: Vec<PathBuf> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let d = &dir;
                    s.spawn(move || {
                        (0..32)
                            .map(|_| unique_temp_path(d, "staging"))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let unique_set: HashSet<&PathBuf> = generated.iter().collect();
        assert_eq!(unique_set.len(), generated.len());

        // 2. Concurrent write_cache_envelope calls succeed without colliding
        let sample: RegistryIndex = serde_json::from_str(SAMPLE_REGISTRY_JSON).unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                let d = &dir;
                let idx = &sample;
                s.spawn(move || {
                    write_cache_envelope(d, idx).expect("concurrent cache write succeeds");
                });
            }
        });
        assert!(read_cache_envelope(&dir).is_some());

        // 3. Concurrent binary installs of the same agent/version never collide on temp/staging paths
        let tar_bytes = build_tar_gz(&[("amp-acp", b"#!/bin/sh\necho concurrent\n")]);
        let tar_sha = sha256_hex(&tar_bytes);
        let agent = RegistryAgent {
            id: "concurrent-agent".into(),
            name: "Concurrent".into(),
            version: "1.0.0".into(),
            description: String::new(),
            repository: None,
            website: None,
            authors: vec![],
            license: None,
            license_url: None,
            icon: None,
            distribution: RegistryDistribution {
                binary: BTreeMap::from([(
                    "linux-x86_64".to_string(),
                    BinaryDistribution {
                        archive: "https://example.com/c.tar.gz".into(),
                        cmd: "./amp-acp".into(),
                        args: vec![],
                        env: BTreeMap::new(),
                        sha256: Some(tar_sha),
                    },
                )]),
                npx: None,
                uvx: None,
            },
        };

        std::thread::scope(|s| {
            for _ in 0..6 {
                let d = &dir;
                let a = &agent;
                let bytes = &tar_bytes;
                s.spawn(move || {
                    let target =
                        resolve_registry_agent_with(a, &BTreeMap::new(), d, "linux-x86_64", |_| {
                            Ok(bytes.clone())
                        })
                        .expect("concurrent install succeeds");
                    assert!(matches!(
                        target,
                        AgentLaunchTarget::Profile { command, .. } if command.exists()
                    ));
                });
            }
        });

        // No leftover temp/staging files in binaries/concurrent-agent
        let entries: Vec<String> = std::fs::read_dir(binary_agent_dir(&dir, &agent.id))
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["1.0.0".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn package_runner_follows_resolution_order_and_checks_path() {
        let package = |name: &str| PackageDistribution {
            package: name.into(),
            args: vec![],
            env: BTreeMap::new(),
        };
        let mut agent = RegistryAgent {
            id: "claude-acp".into(),
            name: "Claude".into(),
            version: "1.0.0".into(),
            description: String::new(),
            repository: None,
            website: None,
            authors: vec![],
            license: None,
            license_url: None,
            icon: None,
            distribution: RegistryDistribution {
                binary: BTreeMap::from([(
                    "linux-x86_64".to_string(),
                    BinaryDistribution {
                        archive: "https://example.com/a.tar.gz".into(),
                        cmd: "./a".into(),
                        args: vec![],
                        env: BTreeMap::new(),
                        sha256: None,
                    },
                )]),
                npx: Some(package("@example/claude-acp")),
                uvx: Some(package("claude-acp")),
            },
        };

        // A binary for this platform wins; elsewhere npx comes before uvx.
        assert_eq!(agent.package_runner("linux-x86_64"), None);
        assert_eq!(
            agent.package_runner("darwin-aarch64"),
            Some(PackageRunner::Npx)
        );
        agent.distribution.npx = None;
        assert_eq!(
            agent.package_runner("darwin-aarch64"),
            Some(PackageRunner::Uvx)
        );
        agent.distribution.npx = Some(package("@example/claude-acp"));

        // Missing from an empty PATH; found once a `npx` executable is on it.
        let empty = std::ffi::OsString::new();
        assert_eq!(
            agent.missing_package_runner_in("darwin-aarch64", Some(&empty)),
            Some(PackageRunner::Npx)
        );
        assert_eq!(
            agent.missing_package_runner_in("linux-x86_64", Some(&empty)),
            None,
            "a platform binary needs no runner"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = std::env::temp_dir()
                .join(format!("agentpool-runner-path-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let npx = dir.join("npx");
            std::fs::write(&npx, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&npx, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                agent.missing_package_runner_in("darwin-aarch64", Some(dir.as_os_str())),
                None
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        let message = PackageRunner::Uvx.missing_message("Fast Agent");
        assert!(
            message.starts_with("Fast Agent runs through `uvx`"),
            "{message}"
        );
        assert!(
            message.contains("Install uv (https://docs.astral.sh/uv/"),
            "{message}"
        );
        assert!(message.contains("different PATH"), "{message}");
    }

    #[test]
    fn upgrading_binary_prunes_older_installed_versions() {
        let tmp = std::env::temp_dir().join(format!(
            "agentpool-registry-prune-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let make_agent = |version: &str| RegistryAgent {
            id: "demo-bin".into(),
            name: "Demo Bin".into(),
            version: version.into(),
            description: String::new(),
            repository: None,
            website: None,
            license: None,
            license_url: None,
            authors: vec![],
            icon: None,
            distribution: RegistryDistribution {
                binary: BTreeMap::from([(
                    "linux-x86_64".to_string(),
                    BinaryDistribution {
                        archive: format!("https://example.com/demo-{version}.tar.gz"),
                        cmd: "./demo".into(),
                        args: vec![],
                        env: BTreeMap::new(),
                        sha256: None,
                    },
                )]),
                npx: None,
                uvx: None,
            },
        };

        let archive = build_tar_gz(&[("demo", b"#!/bin/sh\necho ok\n")]);
        let v1 = make_agent("1.0.0");
        let v2 = make_agent("2.0.0");

        resolve_registry_agent_with(&v1, &BTreeMap::new(), &tmp, "linux-x86_64", |_| {
            Ok(archive.clone())
        })
        .unwrap();
        let v1_dir = binary_install_dir(&tmp, "demo-bin", "1.0.0");
        assert!(v1_dir.join(".installed").is_file());

        resolve_registry_agent_with(&v2, &BTreeMap::new(), &tmp, "linux-x86_64", |_| {
            Ok(archive.clone())
        })
        .unwrap();
        let v2_dir = binary_install_dir(&tmp, "demo-bin", "2.0.0");
        assert!(v2_dir.join(".installed").is_file());
        assert!(
            !v1_dir.exists(),
            "old version directory should be pruned after upgrade"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
