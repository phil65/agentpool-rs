//! The shared `agentpool-mcp serve` in the agents dialog. The app is a client of it like others: it
//! looks, cancels and stops, and can start one, which then does not depend on the app.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentpool_core::services::agent::is_command_available;
use agentpool_core::shared_server::{Overview, SharedServer};

use super::{ActiveModal, AgentsTab, AppState};

const PROGRAM: &str = "agentpool-mcp";
/// How long a server may take to start or to end.
const PATIENCE: Duration = Duration::from_secs(10);

/// What was found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SharedServerView {
    #[default]
    Loading,
    /// None runs. With the program that can start one, if there is one.
    None(Option<PathBuf>),
    /// One of another version runs, which clients of this one don't use.
    OtherVersion(String),
    Running(Overview),
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum SharedServerAction {
    Start(PathBuf),
    Stop,
    Cancel { agent: String, session: String },
    CancelPrompt(u64),
    CancelScript(String),
}

#[derive(Default)]
pub struct SharedServerState {
    pub view: SharedServerView,
    /// Why the last action failed.
    pub error: Option<String>,
    /// An action runs.
    pub busy: bool,
    /// The worker looks again and again as long as this is there.
    watch: Option<Arc<()>>,
}

/// Look at the server for the profile file `agents`. Blocks, for some seconds at worst.
pub fn look(agents: &Path) -> SharedServerView {
    let Some(server) = SharedServer::find(agents) else {
        return SharedServerView::None(program());
    };
    if server.is_same_version() {
        match server.overview() {
            Ok(overview) => return SharedServerView::Running(overview),
            Err(error) if server.is_there() => return SharedServerView::Failed(error.to_string()),
            Err(_) => {}
        }
    } else if server.is_there() {
        return SharedServerView::OtherVersion(server.version);
    }
    SharedServerView::None(program())
}

/// `agentpool-mcp` next to this program, or else on `PATH`.
fn program() -> Option<PathBuf> {
    let name = format!("{PROGRAM}{}", std::env::consts::EXE_SUFFIX);
    let beside = std::env::current_exe()
        .ok()
        .map(|app| app.with_file_name(name));
    let mut programs = beside.into_iter().chain([PathBuf::from(PROGRAM)]);
    programs.find(|program| is_command_available(program))
}

/// Do `action` with the server for the profile file `agents`, and wait until it is done.
pub fn act(agents: &Path, action: SharedServerAction) -> Result<(), String> {
    let server = || SharedServer::find(agents).ok_or("The shared server is gone.");
    match action {
        SharedServerAction::Start(program) => start(&program, agents),
        SharedServerAction::Cancel { agent, session } => server()?
            .cancel(&agent, &session)
            .map_err(|error| error.to_string()),
        SharedServerAction::CancelPrompt(id) => server()?
            .cancel_prompt(id)
            .map_err(|error| error.to_string()),
        SharedServerAction::CancelScript(id) => server()?
            .cancel_script(&id)
            .map_err(|error| error.to_string()),
        SharedServerAction::Stop => {
            server()?.stop().map_err(|error| error.to_string())?;
            let start = Instant::now();
            // It takes its file with it.
            while SharedServer::find(agents).is_some() && start.elapsed() < PATIENCE {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        }
    }
}

/// Start a server that goes on when the app ends.
fn start(program: &Path, agents: &Path) -> Result<(), String> {
    let mut command = Command::new(program);
    command.arg("serve").arg("--agents").arg(agents);
    command.stdin(Stdio::null());
    command.stdout(Stdio::null()).stderr(Stdio::null());
    // Ctrl-C in the app's terminal is not for it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x8;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        );
    }
    let mut server = command
        .spawn()
        .map_err(|error| format!("Could not start {}: {error}", program.display()))?;
    let start = Instant::now();
    let is_up = loop {
        if SharedServer::find(agents).is_some_and(|found| found.is_there()) {
            break true;
        }
        let has_ended = matches!(server.try_wait(), Ok(Some(_)) | Err(_));
        // It may first have to wait for one that is ending.
        if has_ended || start.elapsed() > PATIENCE * 2 {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Or it would stay as a zombie if it ends before the app.
    std::thread::spawn(move || server.wait());
    if !is_up {
        return Err(format!(
            "The shared server did not start. `{PROGRAM} serve` in a terminal tells why."
        ));
    }
    Ok(())
}

impl AppState {
    fn shows_shared_server(&self) -> bool {
        self.active_modal == Some(ActiveModal::AgentsManager)
            && self.agents_modal.tab == AgentsTab::SharedServer
    }

    /// Look at the shared server as long as its tab is shown.
    pub fn watch_shared_server(&mut self) {
        let is_shown = self.shows_shared_server();
        let shared = &mut self.agents_modal.shared_server;
        if !is_shown || shared.watch.is_some() {
            return;
        }
        if let Some(runtime) = &self.runtime {
            let watch = Arc::new(());
            let agents = self.agent_profiles.path().to_owned();
            runtime.watch_shared_server(agents, Arc::downgrade(&watch));
            shared.watch = Some(watch);
        }
    }

    pub fn shared_server_seen(&mut self, view: SharedServerView) {
        let is_shown = self.shows_shared_server();
        let shared = &mut self.agents_modal.shared_server;
        shared.view = view;
        if !is_shown {
            shared.watch = None;
        }
    }

    pub fn act_on_shared_server(&mut self, action: SharedServerAction) {
        if let Some(runtime) = &self.runtime {
            let shared = &mut self.agents_modal.shared_server;
            shared.busy = true;
            shared.error = None;
            let agents = self.agent_profiles.path().to_owned();
            runtime.act_on_shared_server(agents, action);
        }
    }

    pub fn shared_server_acted(&mut self, result: Result<(), String>, view: SharedServerView) {
        let shared = &mut self.agents_modal.shared_server;
        shared.busy = false;
        shared.error = result.err();
        shared.view = view;
    }
}
