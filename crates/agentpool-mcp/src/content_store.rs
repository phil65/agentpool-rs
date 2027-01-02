//! Immutable file contents and directory states. Only the stat cache is tied to
//! a working directory, and losing it (or reopening the store) costs only reads.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix::{Dir, Timestamp};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{Dir, Timestamp};

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

pub(crate) struct Store {
    lists: PathBuf,
    blobs: PathBuf,
    folders: Mutex<HashMap<PathBuf, Cache>>,
}

// A depth-first list, sorted by native name within each directory. Serde's
// OsString representation also round-trips non-UTF-8 names and link targets.
#[derive(Serialize, Deserialize)]
struct Entry {
    path: OsString,
    mode: u32,
    modified: Timestamp,
    kind: Kind,
}

#[derive(Serialize, Deserialize)]
enum Kind {
    Directory,
    File { size: u64, hash: String },
    Link { target: OsString, directory: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Type {
    Directory,
    File,
    Link { directory: bool },
    Special,
}

#[derive(Clone, PartialEq, Eq)]
struct Info {
    kind: Type,
    mode: u32,
    modified: Timestamp,
    size: u64,
    shared: bool,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: Timestamp,
}

type Cache = HashMap<PathBuf, (Info, String)>;

struct Scan<'a> {
    store: &'a Store,
    previous: Cache,
    next: Cache,
    #[cfg(unix)]
    start: (u64, Timestamp),
}

impl Store {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let lists = path.join("lists");
        let blobs = path.join("blobs");
        fs::create_dir_all(&lists)?;
        fs::create_dir_all(&blobs)?;
        Ok(Self {
            lists,
            blobs,
            folders: Mutex::default(),
        })
    }

    fn scan<T>(
        &self,
        folder: &Path,
        work: impl FnOnce(&mut Scan<'_>, &Dir) -> Result<T>,
    ) -> Result<T> {
        let mut folders = self.folders.lock().expect("folder cache");
        let root = Dir::open(folder).with_context(|| format!("opening {}", folder.display()))?;
        let mut scan = Scan {
            store: self,
            previous: folders.remove(folder).unwrap_or_default(),
            next: Cache::new(),
            #[cfg(unix)]
            start: unix::clock(&self.lists)?,
        };
        let result = work(&mut scan, &root)?;
        folders.insert(folder.to_owned(), scan.next);
        Ok(result)
    }

    pub(crate) fn keep(&self, folder: &Path) -> Result<String> {
        self.scan(folder, |scan, root| {
            let mut list = Vec::new();
            scan.collect(root, Path::new(""), &mut list)?;
            let bytes = serde_json::to_vec(&list)?;
            let id = hex(Sha256::digest(&bytes));
            let path = self.lists.join(&id);
            if !path.try_exists()? {
                let mut temp = NamedTempFile::new_in(&self.lists)?;
                temp.write_all(&bytes)?;
                temp.persist(path)?;
            }
            Ok(id)
        })
    }

    pub(crate) fn restore(&self, folder: &Path, id: &str) -> Result<()> {
        ensure!(
            valid_hash(id) && self.lists.join(id).is_file(),
            "unknown state `{id}` for this folder (it may belong to another folder)"
        );
        let bytes = fs::read(self.lists.join(id))?;
        ensure!(hex(Sha256::digest(&bytes)) == id, "damaged state {id}");
        let list: Vec<Entry> = serde_json::from_slice(&bytes)?;
        self.scan(folder, |scan, root| {
            let mut remaining = list.iter().peekable();
            scan.apply(root, Path::new(""), &mut remaining)?;
            ensure!(remaining.next().is_none(), "invalid state {id}");
            Ok(())
        })
    }
}

fn valid_hash(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(64);
    for byte in bytes.as_ref() {
        write!(result, "{byte:02x}").expect("writing to a string");
    }
    result
}

fn hash(file: &mut File) -> Result<String> {
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(hex(digest.finalize()));
        }
        digest.update(&buffer[..n]);
    }
}

impl Scan<'_> {
    fn remember(&mut self, path: &Path, info: Info, hash: &str) {
        // A write in the same filesystem clock tick could be invisible even
        // to ctime. Without a change time (Windows), always read the bytes.
        #[cfg(unix)]
        if info.device == self.start.0 && info.changed < self.start.1 {
            self.next.insert(path.to_owned(), (info, hash.to_owned()));
        }
        #[cfg(windows)]
        let _ = (path, info, hash);
    }

    fn content(
        &self,
        dir: &Dir,
        name: &OsStr,
        path: &Path,
        info: &Info,
        save: bool,
    ) -> Result<String> {
        if let Some((old, hash)) = self.previous.get(path)
            && old == info
            && (!save || self.store.blobs.join(hash).is_file())
        {
            return Ok(hash.clone());
        }
        let mut file = dir.read(name)?;
        let hash = hash(&mut file)?;
        let blob = self.store.blobs.join(&hash);
        if save && !blob.try_exists()? {
            file.rewind()?;
            let mut temp = NamedTempFile::new_in(&self.store.blobs)?;
            ensure!(
                io::copy(&mut file, &mut temp)? == info.size,
                "size changed while saving"
            );
            ensure!(dir.info(name)? == *info, "file changed while saving");
            temp.persist(blob)?;
        }
        Ok(hash)
    }

    fn collect(&mut self, dir: &Dir, parent: &Path, list: &mut Vec<Entry>) -> Result<()> {
        for (name, info) in entries(dir, parent)? {
            let path = parent.join(&name);
            let kind = match info.kind {
                Type::Special => continue,
                Type::Directory => Kind::Directory,
                Type::Link { directory } => Kind::Link {
                    target: dir
                        .target(&name)
                        .with_context(|| path.display().to_string())?,
                    directory,
                },
                Type::File => {
                    let hash = self
                        .content(dir, &name, &path, &info, true)
                        .with_context(|| format!("saving {}", path.display()))?;
                    self.remember(&path, info.clone(), &hash);
                    Kind::File {
                        size: info.size,
                        hash,
                    }
                }
            };
            list.push(Entry {
                path: path.as_os_str().to_owned(),
                mode: info.mode,
                modified: info.modified,
                kind,
            });
            if info.kind == Type::Directory {
                let child = dir
                    .child(&name)
                    .with_context(|| format!("opening {}", path.display()))?;
                self.collect(&child, &path, list)?;
            }
        }
        Ok(())
    }

    // Consume only immediate children. A directory is established before
    // descending, and gets its final timestamp after all its children.
    fn apply(
        &mut self,
        dir: &Dir,
        parent: &Path,
        list: &mut Peekable<std::slice::Iter<'_, Entry>>,
    ) -> Result<()> {
        let mut existing = entries(dir, parent)?;
        while let Some(entry) = list.peek() {
            let path = Path::new(&entry.path);
            if path.parent() != Some(parent) {
                break;
            }
            let entry = list.next().expect("peeked entry");
            let path = Path::new(&entry.path);
            let name = path.file_name().context("missing file name")?;
            self.restore_entry(dir, name, entry, existing.remove(name), list)
                .with_context(|| format!("restoring {}", path.display()))?;
        }
        for (name, info) in existing {
            remove(dir, &name, &info)
                .with_context(|| format!("removing {}", parent.join(name).display()))?;
        }
        Ok(())
    }

    fn restore_entry(
        &mut self,
        dir: &Dir,
        name: &OsStr,
        entry: &Entry,
        mut current: Option<Info>,
        list: &mut Peekable<std::slice::Iter<'_, Entry>>,
    ) -> Result<()> {
        let path = Path::new(&entry.path);
        let same = match (&entry.kind, current.as_ref()) {
            (Kind::Directory, Some(info)) => info.kind == Type::Directory,
            (Kind::Link { target, directory }, Some(info)) => {
                info.kind
                    == (Type::Link {
                        directory: *directory,
                    })
                    && dir.target(name)? == *target
            }
            (Kind::File { size, hash }, Some(info)) => {
                info.kind == Type::File
                    && info.size == *size
                    && self.content(dir, name, path, info, false)? == *hash
            }
            _ => false,
        };
        // Changing metadata through a hard link could change an outside file.
        if let Some(info) = &current
            && (!same
                || (info.shared && (info.mode != entry.mode || info.modified != entry.modified)))
        {
            remove(dir, name, info)?;
            current = None;
        }
        if current.is_none() {
            match &entry.kind {
                Kind::Directory => dir.mkdir(name)?,
                Kind::Link { target, directory } => dir.link(name, target, *directory)?,
                Kind::File { size, hash } => {
                    ensure!(valid_hash(hash), "invalid blob name");
                    let mut source = File::open(self.store.blobs.join(hash))?;
                    let mut file = dir.create(name)?;
                    ensure!(
                        io::copy(&mut source, &mut file)? == *size,
                        "wrong blob size"
                    );
                }
            }
        }
        if matches!(entry.kind, Kind::Directory) {
            self.apply(&dir.child(name)?, path, list)?;
        }
        let mut info = match current {
            Some(info) if info.kind != Type::Directory => info,
            _ => dir.info(name)?,
        };
        if info.mode != entry.mode && !matches!(info.kind, Type::Link { .. }) {
            dir.set_mode(name, entry.mode)?;
            info = dir.info(name)?;
        }
        if info.modified != entry.modified {
            dir.set_time(name, entry.modified)?;
            info = dir.info(name)?;
        }
        if let Kind::File { hash, .. } = &entry.kind {
            self.remember(path, info, hash);
        }
        Ok(())
    }
}

fn entries(dir: &Dir, parent: &Path) -> Result<BTreeMap<OsString, Info>> {
    let mut entries = BTreeMap::new();
    for name in dir
        .names()
        .with_context(|| format!("listing {}", parent.display()))?
    {
        let info = dir
            .info(&name)
            .with_context(|| parent.join(&name).display().to_string())?;
        entries.insert(name, info);
    }
    Ok(entries)
}

fn remove(dir: &Dir, name: &OsStr, info: &Info) -> Result<()> {
    if info.kind == Type::Directory {
        let child = dir.child(name)?;
        for name in child.names()? {
            remove(&child, &name, &child.info(&name)?)?;
        }
    }
    dir.unlink(name, info.kind)
}

#[cfg(test)]
mod tests;
