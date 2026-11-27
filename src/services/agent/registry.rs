//! GPUI-free official ACP Agent Registry client, local cache, and binary installer.
//!
//! Fetches and caches `https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`,
//! resolves platform-appropriate `distribution` entries (`binary`, `npx`, `uvx`), verifies
//! optional SHA-256 checksums, and safely extracts downloaded archives into the local cache.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::profiles::AgentLaunchTarget;

/// Official ACP Agent Registry CDN endpoint.
pub const ACP_REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// How long a cached `registry.json` remains fresh before automatic re-fetch (3 hours).
const REGISTRY_CACHE_TTL_SECS: u64 = 3 * 60 * 60;

/// Maximum binary archive download size (256 MiB).
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum registry index JSON size (16 MiB).
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum registry agent icon download size (2 MiB).
const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;

static ICON_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

impl RegistryAgent {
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
                .join("chatai")
                .join("registry");
        }
    }

    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local_app_data)
                .join("chatai")
                .join("registry");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("chatai").join("registry");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".cache")
                .join("chatai")
                .join("registry");
        }
    }

    std::env::temp_dir().join("chatai-registry")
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
    let tmp_path = cache_dir.join(format!("registry_cache.{}.tmp", std::process::id()));
    std::fs::write(&tmp_path, json)?;
    std::fs::rename(&tmp_path, &path)?;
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

fn download_archive_http(url: &str) -> Result<Vec<u8>> {
    let agent = http_agent(120);
    let mut response = agent
        .get(url)
        .call()
        .with_context(|| format!("Failed to download agent archive from {url}"))?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_ARCHIVE_BYTES)
        .read_to_vec()
        .with_context(|| format!("Failed to read archive payload from {url}"))?;
    Ok(bytes)
}

fn download_icon_http(url: &str) -> Result<Vec<u8>> {
    let agent = http_agent(15);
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
    let seq = ICON_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = icons_dir.join(format!(".{safe_id}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp_path, &bytes) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    Ok(path)
}

/// Fetch or reuse locally cached icons for all registry agents advertising an `icon` URL.
///
/// Failures for individual agents are logged at `debug` level and skipped so a broken icon
/// URL never blocks the registry UI.
pub fn ensure_cached_icons(
    cache_dir: &Path,
    agents: &[RegistryAgent],
) -> BTreeMap<String, PathBuf> {
    ensure_cached_icons_with(cache_dir, agents, download_icon_http)
}

fn ensure_cached_icons_with<F>(
    cache_dir: &Path,
    agents: &[RegistryAgent],
    mut downloader: F,
) -> BTreeMap<String, PathBuf>
where
    F: FnMut(&str) -> Result<Vec<u8>>,
{
    let mut icons = BTreeMap::new();
    for agent in agents {
        let Some(icon_url) = agent
            .icon
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            continue;
        };
        match fetch_and_cache_icon_with(cache_dir, &agent.id, icon_url, |url| downloader(url)) {
            Ok(path) => {
                icons.insert(agent.id.clone(), path);
            }
            Err(err) => {
                tracing::debug!(
                    "Failed to cache icon for registry agent `{}` ({icon_url}): {err}",
                    agent.id
                );
            }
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
    resolve_registry_agent_with(agent, env_overrides, cache_dir, platform, download_archive_http)
}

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

fn ensure_binary_installed<F>(
    agent: &RegistryAgent,
    bin: &BinaryDistribution,
    cache_dir: &Path,
    downloader: F,
) -> Result<PathBuf>
where
    F: FnOnce(&str) -> Result<Vec<u8>>,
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

    let bytes = downloader(&bin.archive)?;
    if let Some(expected_sha) = &bin.sha256 {
        verify_sha256(&bytes, expected_sha)?;
    }

    std::fs::create_dir_all(&id_dir)?;
    let staging_dir = id_dir.join(format!(
        ".staging-{}-{}",
        sanitize_path_segment(&agent.version),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&staging_dir);
    std::fs::create_dir_all(&staging_dir)?;

    let extract_res = extract_archive(&bin.archive, &bytes, &staging_dir);
    if let Err(err) = extract_res {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    let staged_cmd = staging_dir.join(&rel_cmd);
    if !staged_cmd.exists() {
        let _ = std::fs::remove_dir_all(&staging_dir);
        bail!(
            "Extracted archive for `{}` does not contain expected command `{}`",
            agent.id,
            bin.cmd
        );
    }
    ensure_executable(&staged_cmd)?;
    std::fs::write(staging_dir.join(".installed"), &agent.version)?;

    if version_dir.exists() {
        std::fs::remove_dir_all(&version_dir)?;
    }
    std::fs::rename(&staging_dir, &version_dir)?;

    Ok(cmd_path)
}

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Verify that `bytes` matches `expected_hex` (case-insensitive SHA-256).
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<()> {
    let actual = sha256_hex(bytes);
    let expected = expected_hex.trim();
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("SHA-256 mismatch: expected `{expected}`, got `{actual}`");
    }
    Ok(())
}

fn extract_archive(url: &str, bytes: &[u8], dest_dir: &Path) -> Result<()> {
    let url_path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    let is_zip = url_path.ends_with(".zip") || bytes.starts_with(b"PK\x03\x04");
    let is_targz = url_path.ends_with(".tar.gz")
        || url_path.ends_with(".tgz")
        || bytes.starts_with(&[0x1f, 0x8b]);

    if is_zip {
        extract_zip(bytes, dest_dir)
    } else if is_targz {
        extract_tar_gz(bytes, dest_dir)
    } else {
        bail!("Unsupported archive format for `{url}` (expected .tar.gz, .tgz, or .zip)")
    }
}

fn extract_tar_gz(bytes: &[u8], dest_dir: &Path) -> Result<()> {
    let gz = GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(gz);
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
            let mut file = std::fs::File::create(&out_path)?;
            std::io::copy(&mut entry, &mut file)?;
            #[cfg(unix)]
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode));
            }
        }
    }
    Ok(())
}

fn extract_zip(bytes: &[u8], dest_dir: &Path) -> Result<()> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).context("Failed to open zip archive")?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).context("Failed to read zip entry")?;
        let raw_name = entry.name().to_string();
        if raw_name.is_empty() || raw_name == "." || raw_name == "./" {
            continue;
        }
        let rel = safe_relative_path(&raw_name)?;
        let out_path = dest_dir.join(&rel);

        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            std::fs::write(&out_path, &buf)?;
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
    use std::io::Write as _;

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
        assert_eq!(amp.distribution_badges("linux-x86_64"), vec!["binary", "npx"]);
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
        let cache_dir = std::env::temp_dir().join(format!(
            "chatai-registry-test-pkg-{}",
            std::process::id()
        ));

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
            AgentLaunchTarget::Profile {
                command, args, ..
            } => {
                assert_eq!(command, PathBuf::from("uvx"));
                assert_eq!(args, vec!["agentpool", "serve-acp"]);
            }
            other => panic!("unexpected target: {other:?}"),
        }
    }

    #[test]
    fn installs_tar_gz_and_zip_binaries_verifies_sha256_and_caches() {
        let cache_dir = std::env::temp_dir().join(format!(
            "chatai-registry-test-bin-{}",
            std::process::id()
        ));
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
            .sha256 = Some("0000000000000000000000000000000000000000000000000000000000000000".into());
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
        let cache_dir = std::env::temp_dir().join(format!(
            "chatai-registry-test-cache-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cache_dir);

        let sample: RegistryIndex = serde_json::from_str(SAMPLE_REGISTRY_JSON).unwrap();

        // Populate cache
        let loaded = fetch_registry_with(&cache_dir, false, || Ok(sample.clone())).unwrap();
        assert_eq!(loaded.agents.len(), 2);

        // Fresh cache avoids fetcher
        let from_cache = fetch_registry_with(&cache_dir, false, || {
            panic!("should read fresh cache")
        })
        .unwrap();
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
        let cache_dir = std::env::temp_dir().join(format!(
            "chatai-registry-test-icons-{}",
            std::process::id()
        ));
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
        let tar_bytes = build_tar_gz(&[("amp-acp", bin_payload), ("share/data.bin", extra_payload)]);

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

        let expected_size =
            (bin_payload.len() + extra_payload.len() + agent.version.len()) as u64;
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
}
