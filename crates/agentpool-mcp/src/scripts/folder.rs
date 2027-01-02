//! A script owns the working folder. Its Git repository can keep and restore any
//! working folder and knows nothing of scripts. All operations here may block.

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
            states: States(home.join("states")),
            _root: root,
        };
        fs::create_dir(&folder.path)?;
        ensure!(
            !in_work_tree(&folder.path)?,
            "the server's state folder lies in a Git work tree"
        );
        folder.states.init()?;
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
    states: States,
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

fn in_work_tree(path: &Path) -> Result<bool> {
    let output = git(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .context("folder() requires git, could not run git")?;
    // A broken or inaccessible repository must not cause a copy of ignored files.
    if !output.status.success() && output.stderr.starts_with(b"fatal: not a git repository") {
        return Ok(false);
    }
    Ok(checked(output)?.starts_with(b"true"))
}

fn copy_from(source: &Path, target: &Path, home: &Path) -> Result<()> {
    let source = source.canonicalize()?;
    // Walk the disk even for tracked files. A deleted directory might now be a
    // symlink, and following it to copy a tracked child would leave the source.
    let mut files = HashSet::new();
    let mut parents = HashSet::new();
    let filtered = in_work_tree(&source)?;
    if filtered {
        let output = git(&source)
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
    let mut pending = vec![(source, target.to_owned())];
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
                    copy_from(&path, &dest, home)?;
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

/// Only the repository path. The caller supplies the work tree on each operation.
struct States(PathBuf);

impl States {
    fn init(&self) -> Result<()> {
        fs::create_dir(&self.0)?;
        run(git(&self.0).args(["init", "--bare", "--template=", "--quiet"]))?;
        fs::create_dir_all(self.0.join("info"))?;
        // info/attributes takes precedence over every .gitattributes in the tree.
        fs::write(
            self.0.join("info/attributes"),
            "* -text -crlf -ident -filter !eol !working-tree-encoding\n",
        )?;
        Ok(())
    }

    fn command(&self, work: &Path) -> Command {
        let mut cmd = git(work);
        cmd.arg("--git-dir")
            .arg(&self.0)
            .arg("--work-tree")
            .arg(work)
            .args(["-c", "core.symlinks=true", "-c", "core.filemode=true"]);
        cmd
    }

    fn keep(&self, work: &Path) -> Result<String> {
        ensure!(
            work.symlink_metadata()?.is_dir(),
            "the run folder was replaced"
        );
        // Start from an empty index even on repeated keeps. Feed individual files,
        // never directories: a nested repository (even without HEAD) is ordinary
        // working data, and no .gitignore or cached stat result gets a vote.
        let mut names = Vec::new();
        let mut pending = vec![work.to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if entry.file_name() == ".git" {
                    continue;
                }
                let kind = entry.file_type()?;
                let path = entry.path();
                if kind.is_dir() {
                    pending.push(path);
                } else if kind.is_file() || kind.is_symlink() {
                    let relative = path.strip_prefix(work)?;
                    #[cfg(windows)]
                    let relative = relative.to_string_lossy().replace('\\', "/");
                    #[cfg(windows)]
                    names.extend_from_slice(relative.as_bytes());
                    #[cfg(not(windows))]
                    names.extend_from_slice(relative.as_os_str().as_encoded_bytes());
                    names.push(0);
                }
            }
        }

        let git = || self.command(work);
        run(git().args(["read-tree", "--empty"]))?;
        let list = self.0.join("paths");
        fs::write(&list, names)?;
        run(git()
            .args(["update-index", "--add", "-z", "--stdin"])
            .stdin(File::open(list)?))?;
        let tree = run(git().arg("write-tree"))?;
        // Distinct IDs even when two folders keep identical files in the same second.
        let id = run(git().args(["commit-tree", &tree, "-m", &format!("keep {}", nonce())]))?;
        run(git().args(["update-ref", &format!("refs/kept/{id}"), &id]))?;
        Ok(id)
    }

    fn restore(&self, work: &Path, id: &str) -> Result<()> {
        ensure!(
            work.symlink_metadata()?.is_dir(),
            "the run folder was replaced"
        );
        let reference = format!("refs/kept/{id}");
        ensure!(
            matches!(id.len(), 40 | 64)
                && id.bytes().all(|b| b.is_ascii_hexdigit())
                && run(self
                    .command(work)
                    .args(["show-ref", "--verify", "--hash", &reference]))
                .is_ok_and(|hash| hash == id),
            "unknown state `{id}` for this folder (it may belong to another folder)"
        );
        // Materialize the whole state before touching the working files. Keep the
        // directory itself in place, including for processes with this cwd.
        let export = self.0.join(format!("export-{}", nonce()));
        fs::create_dir(&export)?;
        run(self.command(&export).args(["read-tree", "--reset", id]))?;
        run(self.command(&export).args(["checkout-index", "--all"]))?;
        for entry in fs::read_dir(work)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        for entry in fs::read_dir(&export)? {
            let entry = entry?;
            fs::rename(entry.path(), work.join(entry.file_name()))?;
        }
        fs::remove_dir(export)?;
        Ok(())
    }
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
        assert!(!work.join(".git").exists());
        assert!(!nested.join(".git").exists());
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
        assert!(!nested.exists());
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
