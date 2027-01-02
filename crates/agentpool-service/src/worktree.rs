//! Git worktrees for agents to work in, so that several can change the same repository at once.
//!
//! They are detached and outside of the repository: no branch, stash, index or file of the caller is
//! touched. Everything here waits for git, so it belongs on a thread that may block.

use std::ffi::OsStr;
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use agentpool_core::persistence::state_dir;
use anyhow::{Context as _, Result, bail};
use chrono::Local;
use serde_json::{Value, json};

/// A longer diff, in bytes, is only shown as its statistics.
const MAX_DIFF: usize = 10_000;
/// So many commits are shown, and so many files in the statistics.
const MAX_LINES: usize = 50;

/// Git can fail to add a worktree while another one is removed. Several can be added at once.
static REMOVING: RwLock<()> = RwLock::new(());

/// The folder of a call, in a repository with a commit.
#[derive(Debug, Clone)]
pub struct Origin {
    repo: PathBuf,
    /// Below `repo`.
    subfolder: PathBuf,
}

impl Origin {
    pub fn of(cwd: &Path) -> Result<Self> {
        let find = || {
            let origin = Self {
                repo: git(cwd, ["rev-parse", "--show-toplevel"])?.into(),
                subfolder: git(cwd, ["rev-parse", "--show-prefix"])?.into(),
            };
            origin.head()?;
            anyhow::Ok(origin)
        };
        find().with_context(|| format!("No worktree can be made of {}", cwd.display()))
    }

    fn head(&self) -> Result<String> {
        let head = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
        let head = git(&self.repo, head).ok();
        head.context("the repository has no commit yet")
    }

    /// Check out `HEAD` in a new folder.
    pub fn worktree(self) -> Result<Fresh> {
        let all = state_dir().context("there is no folder for the state")?;
        let all = all.join("worktrees");
        std::fs::create_dir_all(&all)?;
        let name = self.repo.file_name().unwrap_or(OsStr::new("repository"));
        // With the time, as the name must not come again: an agent's session belongs to its folder.
        let folder = loop {
            let mut name = name.to_owned();
            name.push(Local::now().format("-%y%m%d-%H%M%S%3f").to_string());
            match std::fs::create_dir(all.join(&name)) {
                Ok(()) => break all.join(name),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(error) => return Err(error).context("could not make a folder"),
            }
        };
        Ok(Fresh(Some(self.check_out(folder)?)))
    }

    fn check_out(self, folder: PathBuf) -> Result<Worktree> {
        let start = self.head()?;
        let is_behind = !git(&self.repo, ["status", "--porcelain"])?.is_empty();
        let worktree = Worktree {
            origin: self,
            folder,
            start,
            is_behind,
        };
        let mut add = command();
        // Forced, as git may still know a folder that somebody has deleted.
        add.args(["worktree", "add", "--force", "--detach", "--quiet"]);
        add.arg(&worktree.folder).arg(&worktree.start);
        let added = {
            let _nobody_removes = REMOVING.read();
            run(&worktree.origin.repo, add)
        };
        if let Err(error) = added {
            // A hook can fail after the checkout. Nobody has worked in it yet.
            let _ = worktree.remove_with(&["--force"]);
            let _ = std::fs::remove_dir(&worktree.folder);
            return Err(error.context("could not make a worktree"));
        }
        // One that git does not track is not there.
        std::fs::create_dir_all(worktree.cwd())?;
        Ok(worktree)
    }
}

/// A worktree without a session yet. Dropped, it is removed.
pub struct Fresh(Option<Worktree>);

impl Fresh {
    pub fn cwd(&self) -> PathBuf {
        self.0.as_ref().expect("not kept yet").cwd()
    }

    pub fn keep(mut self) -> Worktree {
        self.0.take().expect("not kept yet")
    }
}

impl Drop for Fresh {
    fn drop(&mut self) {
        if let Some(worktree) = self.0.take() {
            std::thread::spawn(move || worktree.remove());
        }
    }
}

#[derive(Debug, Clone)]
pub struct Worktree {
    origin: Origin,
    folder: PathBuf,
    /// The commit it was made at.
    start: String,
    /// The repository had changes then that were not committed.
    is_behind: bool,
}

impl Worktree {
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn repository(&self) -> &Path {
        &self.origin.repo
    }

    /// Where the agent works.
    pub fn cwd(&self) -> PathBuf {
        // Joined with nothing, the path would end with a separator.
        if self.origin.subfolder.as_os_str().is_empty() {
            return self.folder.clone();
        }
        self.folder.join(&self.origin.subfolder)
    }

    pub fn exists(&self) -> bool {
        self.folder.exists()
    }

    /// Make it anew in the same folder, at what is now the repository's `HEAD`.
    pub fn again(self) -> Result<Self> {
        self.origin.check_out(self.folder)
    }

    /// Remove it. Git refuses if there are changes or new files.
    pub fn remove(&self) -> Result<()> {
        self.remove_with(&[])
    }

    fn remove_with(&self, options: &[&str]) -> Result<()> {
        let mut remove = command();
        remove.args(["worktree", "remove"]).args(options);
        remove.arg(&self.folder);
        let _nobody_adds = REMOVING.write();
        run(&self.origin.repo, remove).map(drop)
    }

    /// Remove it if the agent has changed nothing.
    pub fn remove_unchanged(&self) {
        if self.exists() && matches!(self.changes(), Ok(None)) {
            let _ = self.remove();
        }
    }

    pub fn report(&self) -> Report {
        Report {
            worktree: self.clone(),
            changes: self.changes(),
            is_removed: false,
        }
    }

    /// `None`: it is as it was made. Files that git ignores don't count.
    fn changes(&self) -> Result<Option<Changes>> {
        let git = |arguments: &[&str]| git(&self.folder, arguments);
        // New files also count if the user has turned them off in the status.
        let status = git(&["status", "--porcelain", "--untracked-files=normal"])?;
        if status.is_empty() && git(&["rev-parse", "HEAD"])? == self.start {
            return Ok(None);
        }
        let new = format!("{}..HEAD", self.start);
        let log = ["log", "--no-show-signature", "--no-color", "--format=%h %s"];
        let limit = format!("--max-count={}", MAX_LINES + 1);
        let log = git(&[&log[..], &[&limit, &new]].concat())?;

        // Git only shows new files that its index knows: in a copy, as the index is the agent's.
        let index = git(&["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
        // The server's end can look at a worktree that is being left.
        static COPIES: AtomicU64 = AtomicU64::new(0);
        let copy = COPIES.fetch_add(1, Ordering::Relaxed);
        let copy = Copy(PathBuf::from(format!("{index}.agentpool-{copy}")));
        if Path::new(&index).exists() {
            std::fs::copy(&index, &copy.0)?;
        }
        let with_copy = |arguments: &[&str]| {
            let mut command = command();
            command.args(arguments).env("GIT_INDEX_FILE", &copy.0);
            command
        };
        run(&self.folder, with_copy(&["add", "--intent-to-add", "."]))?;
        let diff = with_copy(&[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &self.start,
        ]);
        let diff = match read(&self.folder, diff, MAX_DIFF)? {
            Some(diff) => Diff::Whole(diff),
            None => {
                let count = format!("--stat-count={MAX_LINES}");
                let stat = ["diff", "--no-color", "--no-ext-diff", "--no-relative"];
                let stat = [&stat[..], &["--stat=100", &count, &self.start]].concat();
                Diff::Statistics(run(&self.folder, with_copy(&stat))?)
            }
        };
        Ok(Some(Changes {
            commits: log.lines().map(str::to_owned).collect(),
            diff,
        }))
    }
}

/// A file that is only needed for a moment.
struct Copy(PathBuf);

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What the agent has done.
#[derive(Debug)]
struct Changes {
    /// Newest first.
    commits: Vec<String>,
    diff: Diff,
}

/// Against the commit the worktree was made at, with what is not committed and with new files.
#[derive(Debug)]
enum Diff {
    Whole(String),
    Statistics(String),
}

/// What an answer says about the agent's worktree.
#[derive(Debug)]
pub struct Report {
    worktree: Worktree,
    changes: Result<Option<Changes>>,
    is_removed: bool,
}

impl Report {
    pub fn is_unchanged(&self) -> bool {
        matches!(self.changes, Ok(None))
    }

    pub fn removed(&mut self) {
        self.is_removed = true;
    }

    fn start(&self) -> &str {
        self.worktree.start.get(..10).unwrap_or_default()
    }

    /// The same as its text, as fields.
    pub fn describe(&self) -> Value {
        let mut about = json!({ "folder": self.worktree.folder, "made_at": self.start() });
        match &self.changes {
            _ if self.is_removed => about = json!({ "removed": true, "made_at": self.start() }),
            Ok(None) => {}
            Ok(Some(changes)) => {
                let (commits, more) = Self::commits(changes);
                about["commits"] = json!(commits);
                if more {
                    about["more_commits"] = json!(true);
                }
                match &changes.diff {
                    Diff::Whole(diff) => about["diff"] = json!(diff),
                    Diff::Statistics(stat) => about["diff_stat"] = json!(stat),
                }
            }
            Err(error) => about["error"] = json!(format!("{error:#}")),
        }
        if self.worktree.is_behind {
            about["without_uncommitted_changes_of"] = json!(self.worktree.origin.repo);
        }
        about
    }

    /// The commits that are shown, and whether there are more.
    fn commits(changes: &Changes) -> (&[String], bool) {
        let shown = changes.commits.len().min(MAX_LINES);
        (&changes.commits[..shown], changes.commits.len() > shown)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let folder = self.worktree.folder.display();
        let start = self.start();
        match &self.changes {
            _ if self.is_removed => {
                write!(f, "worktree: removed, as nothing was changed at {start}")?;
            }
            Ok(None) => write!(f, "worktree: {folder} (nothing was changed at {start})")?,
            Ok(Some(changes)) => {
                write!(f, "worktree: {folder} (made at {start})")?;
                let (commits, more) = Self::commits(changes);
                if !commits.is_empty() {
                    write!(f, "\ncommits, newest first:\n{}", commits.join("\n"))?;
                }
                if more {
                    f.write_str("\n…")?;
                }
                match &changes.diff {
                    Diff::Whole(diff) => write!(f, "\ndiff with uncommitted changes:\n{diff}")?,
                    Diff::Statistics(stat) => {
                        write!(f, "\nlong diff with uncommitted changes:\n{stat}")?;
                    }
                }
            }
            Err(error) => write!(
                f,
                "worktree: {folder} (made at {start}; what was changed could not be read: {error:#})"
            )?,
        }
        if self.worktree.is_behind {
            let repo = self.worktree.origin.repo.display();
            write!(f, "\nThe uncommitted changes in {repo} were not in it.")?;
        }
        Ok(())
    }
}

fn command() -> Command {
    let mut command = Command::new("git");
    command.args(["-c", "core.quotepath=off", "-c", "core.fsmonitor=false"]);
    command
}

fn git<'a>(folder: &Path, arguments: impl AsRef<[&'a str]>) -> Result<String> {
    let mut command = command();
    command.args(arguments.as_ref());
    run(folder, command)
}

/// What git says, without the last line break.
fn run(folder: &Path, command: Command) -> Result<String> {
    read(folder, command, usize::MAX).map(Option::unwrap_or_default)
}

/// Like [`run`], but `None` if it is longer than `limit`.
fn read(folder: &Path, mut command: Command, limit: usize) -> Result<Option<String>> {
    if !folder.is_dir() {
        bail!("there is no folder {}", folder.display());
    }
    // Set if a git hook has started the client.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    if !command.get_envs().any(|(name, _)| name == "GIT_INDEX_FILE") {
        command.env_remove("GIT_INDEX_FILE");
    }
    // It must neither ask nor touch the index just to look.
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("could not run git")?;
    let mut stderr = child.stderr.take().context("no stderr")?;
    // Beside stdout, as git waits if nobody reads one of them.
    let problem = std::thread::spawn(move || {
        let mut problem = Vec::new();
        let _ = stderr.read_to_end(&mut problem);
        problem
    });
    let stdout = child.stdout.take().context("no stdout")?;
    let mut said = Vec::new();
    let most = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    stdout.take(most).read_to_end(&mut said)?;
    if said.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    }
    let status = child.wait()?;
    if !status.success() {
        let problem = problem.join().unwrap_or_default();
        let problem = String::from_utf8_lossy(&problem).trim().to_owned();
        if problem.is_empty() {
            bail!("git ended with {status}");
        }
        bail!("{problem}");
    }
    let said = String::from_utf8_lossy(&said);
    let said = said.strip_suffix('\n').unwrap_or(&said);
    Ok(Some(said.strip_suffix('\r').unwrap_or(said).to_owned()))
}
