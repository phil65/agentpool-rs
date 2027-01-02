//! Local files and processes on the server.

use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Observation;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Process {
    /// Wait for this process to exit.
    pub pid: u32,
}

impl Process {
    pub async fn check(&self, identity: &mut Option<String>) -> Result<Observation> {
        let pid = self.pid;
        let current = process_identity(pid).await?;
        if current.is_none() || (identity.is_some() && *identity != current) {
            return Ok(Observation::Matched(
                json!({"pid":pid, "already_gone":identity.is_none()}),
            ));
        }
        *identity = current;
        Ok(Observation::Pending(json!({"pid":pid, "running":true})))
    }
}

#[cfg(target_os = "linux")]
async fn process_identity(pid: u32) -> Result<Option<String>> {
    // The command (field 2) can contain spaces, ')' and non-UTF-8 bytes.
    let stat = match tokio::task::spawn_blocking(move || std::fs::read(format!("/proc/{pid}/stat")))
        .await?
    {
        Ok(stat) => stat,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let stat = String::from_utf8_lossy(&stat);
    let (_, fields) = stat.rsplit_once(')').context("Invalid /proc stat")?;
    let mut fields = fields.split_whitespace();
    if matches!(fields.next(), Some("Z" | "X")) {
        return Ok(None);
    }
    // Start time in ticks since boot (field 22).
    Ok(Some(
        fields
            .nth(18)
            .context("Missing process start time")?
            .to_owned(),
    ))
}

#[cfg(all(unix, not(target_os = "linux")))]
async fn process_identity(pid: u32) -> Result<Option<String>> {
    let output = tokio::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat=,lstart="])
        .kill_on_drop(true)
        .output()
        .await?;
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(None);
    }
    ensure!(output.status.success(), "ps failed for PID {pid}");
    let line = String::from_utf8(output.stdout)?;
    let Some((state, start)) = line.trim().split_once(char::is_whitespace) else {
        return Ok(None);
    };
    Ok((!state.starts_with('Z')).then(|| start.trim().to_owned()))
}

#[cfg(windows)]
async fn process_identity(pid: u32) -> Result<Option<String>> {
    let output = tokio::process::Command::new("tasklist")
        .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(output.status.success(), "tasklist failed for PID {pid}");
    let list = String::from_utf8_lossy(&output.stdout);
    Ok(list
        .lines()
        .find(|line| line.contains(&format!("\",\"{pid}\",\"")))
        .and_then(|line| line.split("\",\"").next())
        .map(str::to_owned))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Wait for this path to exist. Relative to the caller's working directory.
    path: PathBuf,
    /// Optional regular expression matched against each line, including existing lines.
    contains: Option<String>,
}

pub struct Log {
    path: PathBuf,
    pattern: Option<Regex>,
    cursor: Cursor,
}

#[derive(Default)]
struct Cursor {
    #[cfg(unix)]
    file: Option<(u64, u64)>,
    offset: u64,
    lines: u64,
    partial: Vec<u8>,
}

impl Log {
    pub fn new(file: File, cwd: Option<&Path>) -> Result<Self> {
        ensure!(!file.path.as_os_str().is_empty(), "Give a file path.");
        let path = if file.path.is_absolute() {
            file.path
        } else {
            cwd.context("Give an absolute path.")?.join(file.path)
        };
        let pattern = file.contains.as_deref().map(Regex::new).transpose()?;
        Ok(Self {
            path,
            pattern,
            cursor: Cursor::default(),
        })
    }

    pub fn summary(&self) -> Value {
        let mut summary = json!({"path":self.path});
        if let Some(pattern) = &self.pattern {
            summary["contains"] = json!(pattern.as_str());
        }
        summary
    }

    pub async fn check(&mut self) -> Result<Observation> {
        // Bound each blocking job so even a scan of a huge log stops promptly on cancellation.
        loop {
            let path = self.path.clone();
            let pattern = self.pattern.clone();
            let mut cursor = std::mem::take(&mut self.cursor);
            let (next, answer) = tokio::task::spawn_blocking(move || {
                let answer = cursor.scan(&path, pattern.as_ref());
                (cursor, answer)
            })
            .await?;
            self.cursor = next;
            if let Some(answer) = answer? {
                return Ok(answer);
            }
        }
    }
}

impl Cursor {
    // None means there is more to read right now.
    fn scan(&mut self, path: &Path, pattern: Option<&Regex>) -> Result<Option<Observation>> {
        let meta = match path.metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                *self = Self::default();
                return Ok(Some(Observation::Pending(json!({"exists":false}))));
            }
            Err(e) => return Err(e.into()),
        };
        let Some(pattern) = pattern else {
            return Ok(Some(Observation::Matched(
                json!({"path":path, "exists":true}),
            )));
        };
        ensure!(meta.is_file(), "Line matching needs a regular file.");
        let mut file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        if meta.len() < self.offset {
            *self = Self::default();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let id = (meta.dev(), meta.ino());
            if self.file != Some(id) {
                *self = Self {
                    file: Some(id),
                    ..Self::default()
                };
            }
        }
        file.seek(SeekFrom::Start(self.offset))?;
        const CHUNK: u64 = 1024 * 1024;
        let mut reader = BufReader::new(file.take(CHUNK));
        loop {
            let n = reader.read_until(b'\n', &mut self.partial)?;
            if n == 0 {
                break;
            }
            self.offset += n as u64;
            ensure!(
                self.partial.len() <= CHUNK as usize,
                "Log line exceeds 1 MiB."
            );
            let complete = self.partial.ends_with(b"\n");
            if !complete && self.offset < meta.len() {
                return Ok(None);
            }
            let line = String::from_utf8_lossy(&self.partial);
            let line = line.strip_suffix('\n').unwrap_or(&line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if pattern.is_match(line) {
                return Ok(Some(Observation::Matched(json!({
                    "path":path, "line":line, "number":self.lines + 1
                }))));
            }
            if complete {
                self.lines += 1;
                self.partial.clear();
            }
        }
        if self.offset < meta.len() {
            return Ok(None);
        }
        Ok(Some(Observation::Pending(
            json!({"exists":true, "lines":self.lines, "bytes":self.offset}),
        )))
    }
}
