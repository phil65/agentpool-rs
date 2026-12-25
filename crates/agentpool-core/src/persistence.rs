//! Atomic, GPUI-free file persistence helpers and shared config directory paths.
//!
//! All persistent JSON stores (`settings.json`, `agents.json`) write via a
//! unique sibling temporary file followed by `sync_all` + `rename`, ensuring
//! partial writes or crashes never corrupt user configuration.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use serde::Serialize;
use serde::de::DeserializeOwned;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Config files that exist but could not be read: they are moved aside before a save replaces them
/// (see [`load_json_or_default`]).
static UNREAD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Most copies of one config file that could not be loaded (see [`load_json_or_default`]).
const MAX_INVALID_COPIES: usize = 100;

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
/// it atomically to `path`. A file there that [`load_json_or_default`] could not read is moved
/// aside first.
pub fn write_json_pretty_atomic<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let mut json = serde_json::to_string_pretty(value)?;
    json.push('\n');
    keep_unread(path)?;
    write_atomic(path, json.as_bytes())?;
    Ok(())
}

/// Load a JSON config file; the default value if it is missing or cannot be used.
///
/// The next save replaces the file. One that cannot be parsed (a typo, a value written by a newer
/// version) is therefore kept as `<file name>.invalid` first. One that cannot be read stays where
/// it is, as that may work again at the next start; [`write_json_pretty_atomic`] moves it to such
/// a name if it is about to replace it.
pub fn load_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> T {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("Cannot read `{}`: {err}. Using defaults", path.display());
                let mut unread = UNREAD.lock().unwrap_or_else(PoisonError::into_inner);
                if !unread.iter().any(|p| p == path) {
                    unread.push(path.to_owned());
                }
            }
            return T::default();
        }
    };
    let error = match serde_json::from_slice(&raw) {
        Ok(value) => return value,
        Err(err) => err,
    };
    match keep_invalid(path, Some(&raw)) {
        Ok(kept) => tracing::warn!(
            "Cannot load `{}`: {error}. Using defaults; the file was kept as `{}`",
            path.display(),
            kept.display()
        ),
        Err(err) => tracing::error!(
            "Cannot load `{}`: {error}. Using defaults; the next save replaces the file, and \
             keeping a copy failed: {err}",
            path.display()
        ),
    }
    T::default()
}

/// Move `path` aside if it could not be read when it was loaded.
fn keep_unread(path: &Path) -> anyhow::Result<()> {
    let mut unread = UNREAD.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(index) = unread.iter().position(|p| p == path) else {
        return Ok(());
    };
    match keep_invalid(path, None) {
        Ok(kept) => tracing::warn!("`{}` was kept as `{}`", path.display(), kept.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(anyhow::Error::new(err).context(format!(
                "`{}` could not be read and cannot be kept under another name",
                path.display()
            )));
        }
    }
    unread.swap_remove(index);
    Ok(())
}

/// Keep the config file `path` with the content `raw` (`None`: not readable) under a free name
/// next to it. A copy from an earlier start is reused.
fn keep_invalid(path: &Path, raw: Option<&[u8]>) -> std::io::Result<PathBuf> {
    for n in 1..=MAX_INVALID_COPIES {
        let mut name = path.as_os_str().to_owned();
        name.push(".invalid");
        if n > 1 {
            name.push(format!("-{n}"));
        }
        let kept = PathBuf::from(name);
        match std::fs::read(&kept) {
            Ok(earlier) if Some(earlier.as_slice()) == raw => return Ok(kept),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if raw.is_some() {
                    // `copy` also keeps the permissions: the file may hold secrets.
                    std::fs::copy(path, &kept)?;
                } else {
                    std::fs::rename(path, &kept)?;
                }
                return Ok(kept);
            }
            _ => {}
        }
    }
    Err(std::io::Error::other("no free file name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_creates_parents_replaces_existing_and_leaves_no_temp_files() {
        let dir =
            std::env::temp_dir().join(format!("chatai-persistence-atomic-{}", std::process::id()));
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
        let dir =
            std::env::temp_dir().join(format!("chatai-persistence-json-{}", std::process::id()));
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

    #[test]
    fn a_config_file_that_cannot_be_parsed_is_kept_once_per_content() {
        type Config = std::collections::BTreeMap<String, u32>;
        let dir =
            std::env::temp_dir().join(format!("chatai-persistence-invalid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("data.json");
        let files = || {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            names
        };

        // A missing or valid file leaves nothing behind.
        assert_eq!(load_json_or_default::<Config>(&target), Config::new());
        write_atomic(&target, br#"{"a": 1}"#).unwrap();
        assert_eq!(load_json_or_default::<Config>(&target)["a"], 1);
        assert_eq!(files(), ["data.json"]);

        // Trailing comma, loaded twice (two starts without a save); then not UTF-8.
        let typo = br#"{"a": 1,}"#;
        let not_utf8 = b"{\"a\xff\": 1}";
        for content in [typo.as_slice(), typo, not_utf8] {
            std::fs::write(&target, content).unwrap();
            assert_eq!(load_json_or_default::<Config>(&target), Config::new());
            assert_eq!(std::fs::read(&target).unwrap(), content);
        }
        assert_eq!(
            files(),
            ["data.json", "data.json.invalid", "data.json.invalid-2"]
        );
        assert_eq!(std::fs::read(dir.join("data.json.invalid")).unwrap(), typo);
        assert_eq!(
            std::fs::read(dir.join("data.json.invalid-2")).unwrap(),
            not_utf8
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_config_file_that_cannot_be_read_is_moved_aside_by_the_first_save() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-persistence-unreadable-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // A directory cannot be read as a file, whatever the user's permissions are.
        let target = dir.join("data.json");
        let kept = dir.join("data.json.invalid");
        std::fs::create_dir_all(target.join("inside")).unwrap();

        // Loading leaves it alone: the next start may be able to read it.
        for _ in 0..2 {
            assert!(load_json_or_default::<serde_json::Value>(&target).is_null());
            assert!(target.join("inside").exists());
            assert!(!kept.exists());
        }

        write_json_pretty_atomic(&target, &1).unwrap();
        assert!(kept.join("inside").exists());
        assert_eq!(load_json_or_default::<u32>(&target), 1);

        // Only once: the file is the app's own again.
        write_json_pretty_atomic(&target, &2).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
