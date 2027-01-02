//! A script owns its working folders and their stores. All operations here may block.

use crate::content_store::Store;
use std::collections::HashSet;
use std::fs::{self, File};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use agentpool_core::persistence::state_dir;
use anyhow::{Context as _, Result, bail, ensure};

fn nonce() -> String {
    format!("{:016x}", RandomState::new().build_hasher().finish())
}

/// One lease per server, held also by any still-running blocking operations.
struct Root {
    path: PathBuf,
    _lease: File,
}

impl Root {
    fn open(all: &Path) -> Result<Self> {
        fs::create_dir_all(all)?;
        // Don't let a second server sweep between creating our directory and locking it.
        let guard = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(all.join("lock"))?;
        guard.lock()?;
        for entry in fs::read_dir(all)?.flatten() {
            if entry.file_name().to_string_lossy().starts_with("server-")
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && let Ok(owner) = File::options().write(true).open(entry.path().join("owner"))
                && owner.try_lock().is_ok()
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        let path = all.join(format!("server-{}", nonce()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        let owner = File::create_new(path.join("owner"))?;
        owner.lock()?;
        Ok(Self {
            path,
            _lease: owner,
        })
    }
}

#[derive(Default)]
pub(super) struct Folders(Mutex<Option<Arc<Root>>>);

impl Folders {
    pub(super) fn create(&self, from: Option<&Path>) -> Result<Folder> {
        let state = state_dir().context("there is no folder for the state")?;
        self.create_in(&state, from)
    }

    fn create_in(&self, state: &Path, from: Option<&Path>) -> Result<Folder> {
        let root = {
            let mut slot = self.0.lock().expect("server folders");
            if slot.is_none() {
                let all = std::path::absolute(state.join("run-folders"))?;
                *slot = Some(Arc::new(Root::open(&all)?));
            }
            Arc::clone(slot.as_ref().expect("just opened"))
        };
        let home = root.path.join(nonce());
        fs::create_dir(&home)?;
        let folder = Folder {
            path: home.join("work"),
            states: Store::open(&home.join("states"))?,
            _root: root,
        };
        fs::create_dir(&folder.path)?;
        ensure!(
            project_root(&home.canonicalize()?)?.is_none(),
            "the server's state folder lies in a Git work tree"
        );
        if let Some(from) = from {
            ensure!(from.is_absolute(), "a relative `from` needs a script cwd");
            ensure!(from.is_dir(), "no folder at {}", from.display());
            copy_from(from, &folder.path, &home.canonicalize()?)
                .with_context(|| format!("could not copy {}", from.display()))?;
        }
        Ok(folder)
    }
}

pub(super) struct Folder {
    pub(super) path: PathBuf,
    states: Store,
    _root: Arc<Root>,
}

impl Drop for Folder {
    fn drop(&mut self) {
        if let Some(home) = self.path.parent() {
            let _ = fs::remove_dir_all(home);
        }
    }
}

impl Folder {
    pub(super) fn keep(&self) -> Result<String> {
        self.states.keep(&self.path)
    }

    pub(super) fn restore(&self, id: &str) -> Result<()> {
        self.states.restore(&self.path, id)
    }
}

/// Ignore inherited repository paths, config injections, user identity and templates.
fn git(at: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            cmd.env_remove(name);
        }
    }
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    cmd.current_dir(at)
        .stdin(Stdio::null())
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "agentpool")
        .env("GIT_AUTHOR_EMAIL", "agentpool@localhost")
        .env("GIT_COMMITTER_NAME", "agentpool")
        .env("GIT_COMMITTER_EMAIL", "agentpool@localhost")
        .args(["-c", "core.fsmonitor=false", "-c", "core.autocrlf=false"])
        .arg("-c")
        .arg(format!("core.excludesFile={null}"))
        .arg("-c")
        .arg(format!("core.attributesFile={null}"))
        .arg("-c")
        .arg(format!("core.hooksPath={null}"));
    cmd
}

fn checked(output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!("git: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(output.stdout)
}

fn run(cmd: &mut Command) -> Result<String> {
    let bytes = checked(cmd.output().context("could not run git")?)?;
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

// Empty folders and plain copies need no Git executable. A linked work tree
// has a .git file instead of a directory. Let Git report broken repositories.
fn project_root(path: &Path) -> Result<Option<&Path>> {
    for parent in path.ancestors() {
        match parent.join(".git").symlink_metadata() {
            Ok(_) => return Ok(Some(parent)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// Fetch the checked-out history into a new object database. No hard links,
/// alternates, remote, source config or hooks. Never check out over disk files.
fn repository(source: &Path, target: &Path) -> Result<()> {
    let format = run(git(source).args(["rev-parse", "--show-object-format"]))?;
    run(git(target).args([
        "init",
        "--quiet",
        "--template=",
        &format!("--object-format={format}"),
    ]))?;
    let branch = git(source)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()?;
    let attached = branch.status.code() != Some(1);
    if attached {
        let reference = String::from_utf8(checked(branch)?)?;
        run(git(target).args(["symbolic-ref", "HEAD", reference.trim_end()]))?;
    }
    let head = git(source)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()?;
    if attached && head.status.code() == Some(1) {
        return Ok(()); // No first commit yet.
    }
    let commit = String::from_utf8(checked(head)?)?;
    run(git(target)
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
        ])
        .arg(source)
        .arg("HEAD"))?;
    let mut update = git(target);
    update.arg("update-ref");
    if !attached {
        update.arg("--no-deref");
    }
    run(update.args(["HEAD", commit.trim()]))?;
    run(git(target).args(["read-tree", "HEAD"]))?;
    Ok(())
}

fn copy_from(source: &Path, target: &Path, home: &Path) -> Result<()> {
    let source = source.canonicalize()?;
    if let Some(root) = project_root(&source)? {
        repository(root, target)?;
        copy_files(root, target, home, true)
    } else {
        copy_files(&source, target, home, false)
    }
}

fn copy_files(source: &Path, target: &Path, home: &Path, filtered: bool) -> Result<()> {
    // Walk the disk even for tracked files. A deleted directory might now be a
    // symlink, and following it to copy a tracked child would leave the source.
    let mut files = HashSet::new();
    let mut parents = HashSet::new();
    if filtered {
        let output = git(source)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .output()?;
        let names = checked(output)?;
        for name in names.split(|&b| b == 0).filter(|name| !name.is_empty()) {
            #[cfg(unix)]
            let name =
                Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name));
            #[cfg(not(unix))]
            let name = Path::new(std::str::from_utf8(name)?);
            let path = source.join(name);
            for parent in path.ancestors().skip(1) {
                if parent == source || !parents.insert(parent.to_owned()) {
                    break;
                }
            }
            files.insert(path);
        }
    }
    let mut pending = vec![(source.to_owned(), target.to_owned())];
    while let Some((dir, to)) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_name() == ".git" || path == home {
                continue;
            }
            let dest = to.join(entry.file_name());
            let kind = entry.file_type()?;
            if filtered && !files.contains(&path) && !parents.contains(&path) {
                continue;
            }
            if kind.is_dir() {
                fs::create_dir(&dest)?;
                if filtered && files.contains(&path) && !parents.contains(&path) {
                    // A submodule or an untracked repository appears as one directory.
                    copy_files(&path, &dest, home, true)?;
                } else {
                    pending.push((path, dest));
                }
            } else if kind.is_symlink() {
                let link = fs::read_link(&path)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(link, dest)?;
                #[cfg(windows)]
                if std::os::windows::fs::FileTypeExt::is_symlink_dir(&kind) {
                    std::os::windows::fs::symlink_dir(link, dest)?;
                } else {
                    std::os::windows::fs::symlink_file(link, dest)?;
                }
            } else if kind.is_file() {
                fs::copy(path, dest)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{How, Script, Scripts};
    use super::*;
    use serde_json::Value;

    #[test]
    fn keeps_disk_bytes_modes_and_links_even_inside_agent_repositories() -> Result<()> {
        let state = tempfile::tempdir()?;
        let source = state.path().join("plain");
        fs::create_dir(&source)?;
        let bytes = b"$Id$\r\nsecond\n";
        fs::write(source.join(".gitattributes"), "*.txt text eol=lf ident\n")?;
        fs::write(source.join(".gitignore"), "ignored*\n")?;
        fs::write(source.join("a.txt"), bytes)?;
        fs::write(source.join("ignored"), [0, 0xff])?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            fs::set_permissions(source.join("a.txt"), fs::Permissions::from_mode(0o755))?;
            symlink("a.txt", source.join("link"))?;
        }
        let folder = Folders::default().create_in(state.path(), Some(&source))?;
        let work = &folder.path;
        assert_eq!(fs::read(work.join("ignored"))?, [0, 0xff]);
        assert!(!work.join(".git").exists());
        run(git(work).args(["init", "--template="]))?;
        let nested = work.join("nested");
        fs::create_dir(&nested)?;
        run(git(&nested).args(["init", "--template="]))?;
        fs::write(nested.join("ignored.txt"), bytes)?;
        let before = folder.keep()?;
        assert!(nested.join(".git").is_dir());
        fs::write(work.join("a.txt"), "changed")?;
        fs::write(work.join("ignored-new"), "new")?;
        fs::remove_file(work.join("ignored"))?;
        fs::remove_file(nested.join("ignored.txt"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::remove_file(work.join("link"))?;
            fs::set_permissions(work.join("a.txt"), fs::Permissions::from_mode(0o644))?;
        }
        let after = folder.keep()?;
        assert!(folder.restore("HEAD").is_err());
        assert_eq!(fs::read(work.join("a.txt"))?, b"changed");
        folder.restore(&before)?;
        assert!(work.join(".git").is_dir());
        assert!(nested.join(".git").is_dir());
        assert_eq!(fs::read(nested.join("ignored.txt"))?, bytes);
        assert_eq!(fs::read(work.join("a.txt"))?, bytes);
        assert_eq!(fs::read(work.join("ignored"))?, [0, 0xff]);
        assert!(!work.join("ignored-new").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_ne!(
                work.join("a.txt").metadata()?.permissions().mode() & 0o100,
                0
            );
            assert_eq!(fs::read_link(work.join("link"))?, Path::new("a.txt"));
        }
        folder.restore(&after)?;
        assert_eq!(fs::read(work.join("a.txt"))?, b"changed");
        assert!(!work.join("ignored").exists());
        assert!(nested.join(".git").is_dir());
        assert!(!nested.join("ignored.txt").exists());
        Ok(())
    }

    #[test]
    fn restores_an_agents_commits_and_index() -> Result<()> {
        let state = tempfile::tempdir()?;
        let folder = Folders::default().create_in(state.path(), None)?;
        let work = &folder.path;
        run(git(work).args(["init", "--template="]))?;
        fs::write(work.join("file"), "first")?;
        run(git(work).args(["add", "file"]))?;
        run(git(work).args(["commit", "-m", "first"]))?;
        let head = run(git(work).args(["rev-parse", "HEAD"]))?;
        let id = folder.keep()?;
        fs::write(work.join("file"), "second")?;
        run(git(work).args(["commit", "-am", "second"]))?;
        assert_ne!(run(git(work).args(["rev-parse", "HEAD"]))?, head);
        folder.restore(&id)?;
        assert_eq!(run(git(work).args(["rev-parse", "HEAD"]))?, head);
        assert!(run(git(work).args(["status", "--porcelain"]))?.is_empty());
        run(git(work).arg("fsck"))?;
        Ok(())
    }

    #[tokio::test]
    async fn forgotten_even_if_a_reader_still_has_the_script() -> Result<()> {
        let state = tempfile::tempdir()?;
        let scripts = Scripts::default();
        let script = Arc::new(Script::new(String::new(), None, None));
        scripts.add(&script)?;
        let folder = scripts.folders.create_in(state.path(), None)?;
        folder.keep()?;
        let home = folder.path.parent().unwrap().to_owned();
        script
            .lock()
            .folders
            .insert(folder.path.clone(), Arc::new(folder));
        script.end(How::Finished, Ok(Value::Null));
        assert!(scripts.find(script.id()).is_ok());
        assert!(home.join("work").is_dir() && home.join("states").is_dir());
        script.lock().end.as_mut().unwrap().bytes = super::super::KEPT_BYTES + 1;
        assert!(scripts.find(script.id()).is_err());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while home.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }
}
