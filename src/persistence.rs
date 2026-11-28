//! Atomic, GPUI-free file persistence helpers and shared config directory paths.
//!
//! All persistent JSON stores (`settings.json`, `agents.json`) write via a
//! unique sibling temporary file followed by `sync_all` + `rename`, ensuring
//! partial writes or crashes never corrupt user configuration.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const APP_DIR_NAME: &str = "agentpool-rs";
const LEGACY_APP_DIR_NAME: &str = "chatai";

fn platform_config_dir(app_dir: &str) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return Some(
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join(app_dir),
            );
        }
    }

    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return Some(PathBuf::from(appdata).join(app_dir));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Some(PathBuf::from(xdg).join(app_dir));
        }
        if let Some(home) = std::env::var_os("HOME") {
            return Some(PathBuf::from(home).join(".config").join(app_dir));
        }
    }

    None
}

/// Platform-standard config directory for `agentpool-rs` (`~/.config/agentpool-rs`,
/// `~/Library/Application Support/agentpool-rs`, or `%APPDATA%\agentpool-rs`).
pub fn config_dir() -> Option<PathBuf> {
    platform_config_dir(APP_DIR_NAME)
}

/// Resolve a named config file inside [`config_dir`], falling back to a local
/// `agentpool-rs-<file_name>` path if no platform config directory is available.
pub fn config_file_path(file_name: &str) -> PathBuf {
    if let Some(dir) = config_dir() {
        dir.join(file_name)
    } else {
        PathBuf::from(format!("{APP_DIR_NAME}-{file_name}"))
    }
}

/// Legacy config file path from earlier `chatai` builds, used for seamless one-way
/// read fallback when the new `agentpool-rs` config file does not exist yet.
pub fn legacy_config_file_path(file_name: &str) -> Option<PathBuf> {
    platform_config_dir(LEGACY_APP_DIR_NAME).map(|dir| dir.join(file_name))
}

/// Atomically write `bytes` to `path` by writing to a unique sibling temporary
/// file in the same directory, flushing/syncing, and renaming into place.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        let _ = file.sync_all();
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_file(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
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

/// Serialize `value` as pretty-printed JSON with a trailing newline and write
/// it atomically to `path`.
pub fn write_json_pretty_atomic<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let mut json = serde_json::to_string_pretty(value)?;
    json.push('\n');
    write_atomic(path, json.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_creates_parents_replaces_existing_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-persistence-atomic-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("nested").join("config.json");

        write_atomic(&target, b"{\"v\": 1}\n").expect("first atomic write");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\": 1}\n");

        write_atomic(&target, b"{\"v\": 2}\n").expect("second atomic overwrite");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\": 2}\n");

        let entries: Vec<String> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_json_pretty_atomic_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-persistence-json-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("data.json");

        let payload = serde_json::json!({ "hello": "world", "count": 42 });
        write_json_pretty_atomic(&target, &payload).expect("atomic json write");

        let raw = std::fs::read_to_string(&target).unwrap();
        assert!(raw.ends_with('\n'));
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, payload);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
