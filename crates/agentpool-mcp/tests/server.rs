//! The server as a client sees it: the real binary on stdio with a fake agent behind it, alone or
//! passing everything on to a shared one.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use agentpool_core::shared_server::SharedServer;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

#[path = "server/acp_access.rs"]
mod acp_access;
#[path = "server/decisions.rs"]
mod decisions;
#[path = "server/permissions.rs"]
mod permissions;
#[path = "server/queue.rs"]
mod queue;
#[path = "server/scripts.rs"]
mod scripts;
#[path = "server/session_activity.rs"]
mod session_activity;
#[path = "server/session_setup.rs"]
mod session_setup;
#[path = "server/viewers.rs"]
mod viewers;
#[path = "server/waits.rs"]
mod waits;

const PATIENCE: Duration = Duration::from_secs(30);

struct Client {
    server: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    requests: u64,
    capabilities: Value,
    name: &'static str,
    folder: Folder,
}

/// Has the agents, and everything else a server reads or writes.
type Folder = Rc<tempfile::TempDir>;

/// Next to the server's binary: `cargo test` builds the examples too.
fn example(name: &str) -> PathBuf {
    let server = Path::new(env!("CARGO_BIN_EXE_agentpool-mcp"));
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    server.parent().unwrap().join("examples").join(name)
}

fn folder() -> Folder {
    let folder = tempfile::tempdir().unwrap();
    let profiles = folder.path().join("agents.json");
    let profile = |id: &str, command: PathBuf, args: &[&str]| {
        json!({
            "id": id, "name": format!("The {id}"),
            "source": { "type": "custom", "command": command, "args": args },
        })
    };
    let mut off = profile("off", example("fake_agent"), &[]);
    off["disabled"] = json!(true);
    let agents = json!({ "agents": [
        off,
        profile("fake", example("fake_agent"), &[]),
        profile("v1", example("fake_v1_agent"), &[]),
        profile("v1-echo", example("fake_v1_agent"), &["echo"]),
        profile("broken", folder.path().join("missing"), &[]),
        profile("many", example("fake_agent"), &["many"]),
        profile("quota", example("fake_agent"), &["quota"]),
        profile("in-session", example("fake_agent"), &["in-session"]),
        profile("forgets", example("fake_v1_agent"), &["forgets"]),
        profile("levels", example("fake_agent"), &["levels"]),
        profile("over-acp", example("fake_agent"), &["over-acp"]),
        profile("other", example("fake_agent"), &["other"]),
        profile("slow", example("fake_agent"), &["slow"]),
        profile("early", example("fake_agent"), &["early"]),
        profile("claude", example("fake_agent"), &["claude"]),
        profile("queues", example("fake_agent"), &["queues"]),
    ] });
    std::fs::write(&profiles, agents.to_string()).unwrap();
    // Recent copies of the model catalog and the scores, so that no test needs the network.
    // The second is macOS's folder.
    let models = ["agentpool-rs", "Library/Caches/agentpool-rs"]
        .map(|cache| folder.path().join(cache).join("models"));
    let catalog = json!({ "maker": { "id": "maker", "name": "Maker", "models": { "large": {
        "id": "large", "name": "Large", "canonical_model_id": "maker/large",
        "description": "Sees everything", "modalities": { "input": ["text", "video"] },
        "limit": { "context": 1000 }, "cost": {
            "input": 3, "output": 15.5,
            "tiers": [{ "tier": { "type": "context", "size": 500 }, "input": 6, "output": 20 }],
        },
    } } } });
    let benchmarks = json!([
        { "id": "maker/large", "name": "Maker: Large", "indexes": { "coding_agent": 60, "legal": 7.5 },
          "elo": { "agents": { "webapps": 1200.4 } }, "faster_than_percent": 75 },
        { "id": "maker/small", "name": "Maker: Small", "indexes": {}, "elo": {} },
        { "id": "other/medium", "name": "Other: Medium", "indexes": { "coding_agent": 50 }, "elo": {} },
        { "id": "other/tiny", "name": "Other: Tiny", "indexes": { "coding_agent": 40 }, "elo": {} },
    ]);
    for models in models {
        std::fs::create_dir_all(&models).unwrap();
        std::fs::write(models.join("models-dev.txt"), format!("\n{catalog}")).unwrap();
        std::fs::write(models.join("model-benchmarks.json"), benchmarks.to_string()).unwrap();
    }
    Rc::new(folder)
}

/// The server's binary, with all of the user's folders in `folder`.
fn server(folder: &Folder) -> Command {
    server_at(Path::new(env!("CARGO_BIN_EXE_agentpool-mcp")), folder)
}

fn server_at(program: &Path, folder: &Folder) -> Command {
    let mut server = Command::new(program);
    for name in [
        "HOME",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        server.env(name, folder.path());
    }
    // The sessions of other agents
    for (name, value) in [
        ("CLAUDE_CONFIG_DIR", "claude"),
        ("CODEX_HOME", "codex"),
        ("XDG_DATA_HOME", "data"),
        ("USERPROFILE", ""),
    ] {
        server.env(name, folder.path().join(value));
    }
    server.env_remove("OPENCODE_DB").env("TZ", "UTC");
    // Give multi-prompt tests ample deterministic memory so host RAM pressure never flakes them.
    server.env(
        "AGENTPOOL_MCP_TEST_MACHINE",
        r#"{"cpus":4,"memory":{"total":64000000000,"available":32000000000}}"#,
    );
    // Of the session that runs the tests.
    server.env_remove("CLAUDE_CODE_MESSAGING_SOCKET");
    git_settings(&mut server);
    server
        .arg("--agents")
        .arg(folder.path().join("agents.json"));
    server
}

/// Git without the user's configuration, for the tests and the agents.
fn git_settings(command: &mut Command) {
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        command.env_remove(name);
    }
    for (name, value) in [
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_AUTHOR_NAME", "Test"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ] {
        command.env(name, value);
    }
}

fn git(folder: &Path, arguments: &[&str]) -> String {
    try_git(folder, arguments).unwrap()
}

fn try_git(folder: &Path, arguments: &[&str]) -> Result<String, String> {
    let mut git = Command::new("git");
    git_settings(&mut git);
    let done = git.args(arguments).current_dir(folder).output().unwrap();
    if !done.status.success() {
        return Err(format!("{arguments:?}: {done:?}"));
    }
    Ok(String::from_utf8(done.stdout).unwrap().trim().to_owned())
}

/// A repository with a commit, and in it the folder `sub`.
fn repository(folder: &Folder) -> PathBuf {
    let repo = folder.path().join("project");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "--quiet"]);
    for file in ["a.txt", "sub/a.txt"] {
        std::fs::write(repo.join(file), "first\n").unwrap();
    }
    // What the agent writes when it is cancelled.
    std::fs::write(repo.join(".gitignore"), "cancelled\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "First"]);
    repo
}

/// The repository's worktrees besides its own folder.
fn worktrees(repo: &Path) -> Vec<PathBuf> {
    // Git can fail while one is removed.
    let list = || try_git(repo, &["worktree", "list", "--porcelain"]);
    let list = list().or_else(|_| list()).unwrap();
    let folders = list
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "));
    folders.skip(1).map(PathBuf::from).collect()
}

fn wait_until(what: &str, is_so: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The folder that an answer names.
fn worktree_of(about: &str) -> PathBuf {
    let line = about
        .lines()
        .find_map(|line| line.strip_prefix("worktree: "));
    let (folder, _) = line.expect(about).rsplit_once(" (").expect(about);
    PathBuf::from(folder)
}

impl Client {
    fn new(capabilities: Value) -> Self {
        Self::start_in(&folder(), capabilities, &[])
    }

    /// A server that ends agents soon.
    fn with_idle(seconds: &str) -> Self {
        Self::start_in(&folder(), can_all(), &["--idle", seconds])
    }

    fn start_in(folder: &Folder, capabilities: Value, arguments: &[&str]) -> Self {
        let mut server = server(folder);
        server.args(arguments);
        Self::of(server, folder, capabilities)
    }

    fn of(mut server: Command, folder: &Folder, capabilities: Value) -> Self {
        let mut server = server
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = server.stdin.take();
        let stdout = BufReader::new(server.stdout.take().unwrap());
        let (tx, messages) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        Self {
            server,
            stdin,
            messages,
            requests: 0,
            capabilities,
            name: "test",
            folder: Rc::clone(folder),
        }
    }

    /// A client with background tasks whose user can be asked.
    fn with_tasks() -> Self {
        Self::new(can_all())
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let message = self.message(method, params);
        assert!(message.get("error").is_none(), "{message}");
        message["result"].clone()
    }

    /// The answer to a request, also if it is an error.
    fn message(&mut self, method: &str, mut params: Value) -> Value {
        self.requests += 1;
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": self.name, "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": self.capabilities,
        });
        let request = json!({
            "jsonrpc": "2.0", "id": self.requests, "method": method, "params": params,
        });
        writeln!(self.stdin.as_mut().unwrap(), "{request}").unwrap();
        loop {
            let message = self.messages.recv_timeout(PATIENCE).expect("an answer");
            if message["id"] == self.requests {
                return message;
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
    }

    fn ask(&mut self, prompt: &str, more: Value) -> Value {
        let mut arguments = json!({
            "agent": "fake", "prompt": prompt, "cwd": self.folder.path(),
        });
        for (key, value) in more.as_object().unwrap() {
            arguments[key] = value.clone();
        }
        self.call("ask_agent", arguments)
    }

    /// Start a task and return its ID.
    fn start(&mut self, prompt: &str, more: Value) -> String {
        let created = self.ask(prompt, more);
        assert_eq!(created["resultType"], "task", "{created}");
        created["taskId"].as_str().unwrap().to_owned()
    }

    /// The task once its status is no longer `working`.
    fn wait(&mut self, task: &str) -> Value {
        let start = Instant::now();
        loop {
            let state = self.request("tasks/get", json!({ "taskId": task }));
            if state["status"] != "working" {
                return state;
            }
            assert!(start.elapsed() < PATIENCE, "{state}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The answer to a prompt that has to fail.
    fn failure(&mut self, prompt: &str, more: Value) -> String {
        let task = self.start(prompt, more);
        let state = self.wait(&task);
        assert_eq!(state["result"]["isError"], true, "{state}");
        texts(&state["result"]).0
    }

    fn overview(&mut self) -> Value {
        let (text, _) = texts(&self.call("running_prompts", json!({})));
        serde_json::from_str(&text).unwrap()
    }

    /// The overview once it is as wanted.
    fn overview_when(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let overview = self.overview();
            if wanted(&overview) {
                return overview;
            }
            assert!(start.elapsed() < PATIENCE, "{overview}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_end_of_agents(&mut self) {
        self.overview_when(|overview| overview["agents"] == json!([]));
    }

    fn finish(&mut self, prompt: &str, more: Value) -> (String, String) {
        let task = self.start(prompt, more);
        let state = self.wait(&task);
        assert_eq!(state["status"], "completed", "{state}");
        texts(&state["result"])
    }
}

/// What a client with background tasks and a user says of itself.
fn can_all() -> Value {
    json!({
        "elicitation": { "form": {} },
        "extensions": { "io.modelcontextprotocol/tasks": {} },
    })
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

/// The answer and what is said about it.
fn texts(result: &Value) -> (String, String) {
    let text = |index: usize| {
        let text = result["content"][index]["text"].as_str();
        text.unwrap_or_default().to_owned()
    };
    (text(0), text(1))
}

#[test]
fn an_agent_that_is_turned_off_is_not_offered() {
    let mut client = Client::with_tasks();
    let (text, _) = texts(&client.call("agent_info", json!({})));
    assert!(!text.contains(r#""id":"off""#), "{text}");
    assert!(text.contains(r#""turned_off":["off"]"#), "{text}");
    for name in ["off", "The off"] {
        let (text, _) = texts(&client.call("agent_info", json!({ "agent": name })));
        assert!(text.contains("`off` is turned off"), "{text}");
    }
}

#[test]
fn the_tools_say_which_agents_there_are() {
    let mut client = Client::with_tasks();
    let tools = client.request("tools/list", json!({}))["tools"].clone();
    let agents = |tool: &str, place: &str| {
        let mut all = tools.as_array().unwrap().iter();
        let tool = all.find(|one| one["name"] == tool).unwrap();
        tool["inputSchema"].pointer(place).unwrap()["enum"].clone()
    };
    let has = |values: &Value, id: &str| values.as_array().unwrap().contains(&json!(id));
    for tool in ["ask_agent", "agent_info"] {
        for place in [
            "/properties/agent",
            "/properties/pick/properties/agents/items",
        ] {
            let values = agents(tool, place);
            assert!(has(&values, "fake") && !has(&values, "off"), "{values}");
        }
    }
    let values = agents("set_agent_enabled", "/properties/agent");
    assert!(has(&values, "fake") && has(&values, "off"), "{values}");
}

#[test]
fn an_unknown_agent_is_refused_at_once() {
    let mut client = Client::with_tasks();
    let folder = client.folder.path().to_owned();
    let ask = json!({ "agent": "nobody", "prompt": "hello", "cwd": folder });
    let answer = client.call("ask_agent", ask);
    assert!(answer.get("taskId").is_none(), "{answer}");
    let (text, _) = texts(&answer);
    assert!(
        text.contains("There is no agent `nobody`. Known: "),
        "{text}"
    );
}

#[test]
fn an_agent_can_be_turned_on_and_off() {
    let mut client = Client::with_tasks();
    let profiles = client.folder.path().join("agents.json");
    let mut set = |agent: &str, enabled: bool| {
        let set = json!({ "agent": agent, "enabled": enabled });
        texts(&client.call("set_agent_enabled", set)).0
    };
    assert_eq!(set("The off", true), "`off` is on.");
    assert_eq!(set("fake", false), "`fake` is off.");
    assert_eq!(set("fake", false), "`fake` is off.");
    assert!(set("nobody", true).contains("There is no agent"));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(profiles).unwrap()).unwrap();
    let is_off = |agent: &&Value| agent["disabled"] == true;
    let off: Vec<&Value> = saved["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(is_off)
        .collect();
    assert_eq!(off.len(), 1);
    assert_eq!(off[0]["id"], "fake");
    let (answer, _) = client.finish("hello", json!({ "agent": "off" }));
    assert!(answer.starts_with("hello (prompt 1"), "{answer}");
}

#[test]
fn lists_models_modes_and_quota_and_says_what_is_broken() {
    let mut client = Client::with_tasks();
    let (text, _) = texts(&client.call("agent_info", json!({})));
    let list: Value = serde_json::from_str(&text).unwrap();
    let [fake, v1, v1_echo, broken, ..] = list["agents"].as_array().unwrap().as_slice() else {
        panic!("{list}");
    };
    assert_eq!(fake["id"], "fake");
    assert_eq!(
        fake["options"][0],
        json!({ "id": "model", "default": "small", "values": ["small", "large"] })
    );
    let options = json!([
        { "id": "model", "default": "small", "values": ["small", "large"] },
        { "id": "mode", "default": "edit", "values": ["edit", "read-only"] },
    ]);
    assert_eq!(v1["options"], options, "{v1}");
    assert_eq!(v1_echo["options"], options, "{v1_echo}");
    assert_eq!(fake["accepts"], json!(["text", "image"]));
    assert_eq!(v1["accepts"], json!(["text"]));
    assert_eq!(fake["delivery"], json!(["steer", "queue"]));
    assert_eq!(v1["delivery"], json!(["queue"]));
    assert!(fake.get("initialize").is_none());
    assert_eq!(fake["quota"][0]["meters"][0]["used_percent"], 42.0);
    assert_eq!(broken["id"], "broken");
    assert!(broken["unavailable"].is_string(), "{broken}");
}

#[test]
fn one_agent_is_shown_with_all_it_says_of_itself() {
    let mut client = Client::with_tasks();
    let (text, _) = texts(&client.call("agent_info", json!({ "agent": "fake" })));
    let list: Value = serde_json::from_str(&text).unwrap();
    let said = &list["agents"][0]["initialize"];
    assert_eq!(said["info"]["name"], "fake");
    assert_eq!(said["_meta"]["fake"]["steering"], true);
}

#[test]
fn long_lists_come_in_pages_and_can_be_searched() {
    let mut client = Client::with_tasks();
    let mut info = |arguments: Value| {
        let (text, _) = texts(&client.call("agent_info", arguments));
        let list: Value = serde_json::from_str(&text).unwrap();
        list["agents"][0].clone()
    };

    let first = info(json!({}));
    let voice = &first["options"][2];
    assert_eq!(voice["values"].as_array().unwrap().len(), 50);
    assert_eq!(voice["values"][0], "voice-1");
    assert_eq!(
        (&voice["more_values"], &first["next_page"]),
        (&json!(70), &json!(2))
    );

    let last = info(json!({ "agent": "fake", "page": 3 }));
    // Only what goes on: the short lists and the rest were on the first page.
    assert_eq!(last["options"].as_array().unwrap().len(), 1);
    let values = last["options"][0]["values"].as_array().unwrap();
    assert_eq!(values.len(), 20);
    assert_eq!(
        values[19],
        json!({ "value": "voice-120", "description": "Speaks like number 120" })
    );
    assert!(last.get("next_page").is_none());
    assert_eq!(last["initialize"]["info"]["name"], "fake");

    // Past the end, which is not an agent without options.
    let past = info(json!({ "agent": "fake", "page": 4 }));
    assert_eq!((&past["options"], &past["pages"]), (&json!([]), &json!(3)));

    // A search keeps short options with no matches on the first page.
    let found = info(json!({ "search": "Number 12" }));
    assert!(found.get("initialize").is_none());
    assert_eq!(found["options"][0]["values"].as_array().unwrap().len(), 2);
    assert_eq!(found["options"][1]["values"], json!(["edit", "read-only"]));
    let voice = &found["options"][2];
    let values = voice["values"].as_array().unwrap();
    let values: Vec<_> = values.iter().map(|found| &found["value"]).collect();
    assert_eq!(values, ["voice-12", "voice-112", "voice-120"]);
    assert_eq!(voice["of"], 120);
    let nothing = info(json!({ "agent": "fake", "search": "nothing" }));
    assert_eq!(nothing["initialize"]["info"]["name"], "fake");
    assert_eq!(
        nothing["options"][1]["values"],
        json!(["edit", "read-only"])
    );
    assert_eq!(nothing["options"][2]["values"], json!([]));
    assert_eq!(nothing["options"][2]["of"], 120);
    let model = info(json!({"agent":"fake","search":"small"}));
    assert_eq!(model["options"][0]["values"], json!(["small"]));
    assert_eq!(model["options"][0]["of"], 2);
    assert_eq!(model["options"][1]["values"], json!(["edit", "read-only"]));
    let many = info(json!({"agent":"many","search":"nothing"}));
    assert_eq!(many["options"][0]["values"], json!([]));
    assert_eq!(many["options"][0]["of"], 11);

    // Among all agents, those where nothing is found are only named.
    let (text, _) = texts(&client.call("agent_info", json!({ "search": "Number 12" })));
    let list: Value = serde_json::from_str(&text).unwrap();
    let listed: Vec<_> = list["agents"].as_array().unwrap().iter().collect();
    let listed: Vec<_> = listed.iter().map(|agent| &agent["id"]).collect();
    let named = list["no_match"].as_array().unwrap();
    // One that does not answer is still listed with its error.
    assert!(listed.contains(&&json!("fake")) && listed.contains(&&json!("broken")));
    assert!(named.contains(&json!("v1")) && !named.contains(&json!("fake")));
    assert!(named.iter().all(|id| !listed.contains(&id)), "{list}");

    // Also on a further page, where the others have nothing more.
    let further = json!({ "search": "voice", "page": 2 });
    let (text, _) = texts(&client.call("agent_info", further));
    let list: Value = serde_json::from_str(&text).unwrap();
    let named = list["no_match"].as_array().unwrap();
    assert!(named.contains(&json!("v1")) && !named.contains(&json!("fake")));
}

#[test]
fn models_are_described_with_what_the_catalog_knows() {
    let mut client = Client::with_tasks();
    let mut models = |arguments: Value| {
        let (text, _) = texts(&client.call("agent_info", arguments));
        let list: Value = serde_json::from_str(&text).unwrap();
        // What is said about the values belongs to those that are shown.
        let notes = list["about_models"].to_string();
        let agents = list["agents"].to_string();
        for (source, value) in [
            ("Artificial Analysis", "scores"),
            ("Design Arena", "design_arena_elo"),
            ("a subscription", "faster_than_percent"),
        ] {
            assert_eq!(notes.contains(source), agents.contains(value), "{list}");
        }
        let values = list["agents"][0]["options"][0]["values"].clone();
        (values, notes.contains("more scores"))
    };
    let mut large = json!({
        "value": "large", "description": "Sees everything", "accepts": ["text", "video"],
        "context": 1000, "api_usd_per_mtok": {
            "input": 3.0, "output": 15.5,
            "long_context": [{ "over_tokens": 500, "input": 6.0, "output": 20.0 }],
        },
        "scores": { "coding_agent": 60, "legal": 7.5 },
        "design_arena_elo": { "agents": { "webapps": 1200 } }, "faster_than_percent": 75,
    });
    let all = models(json!({ "agent": "fake" }));
    assert_eq!(all, (json!(["small", large]), false));
    assert_eq!(
        models(json!({ "search": "video" })),
        (json!([large]), false)
    );
    assert_eq!(models(json!({})), (json!(["small", "large"]), false));

    // Among many models only the main things.
    large["scores"] = json!({ "coding_agent": 60 });
    large.as_object_mut().unwrap().remove("design_arena_elo");
    let (values, more) = models(json!({ "agent": "many" }));
    assert_eq!((&values[1], more), (&large, true));
}

#[test]
fn the_measure_names_need_no_agents() {
    let folder = folder();
    std::fs::write(folder.path().join("agents.json"), r#"{"agents":[]}"#).unwrap();
    let mut client = Client::start_in(&folder, can_all(), &[]);
    let names = client.json("agent_info", json!({ "measures": true }));
    assert_eq!(
        names,
        json!({
            "measures": ["coding_agent", "legal", "price", "speed", "webapps"],
            "min_only": ["quota"],
        })
    );
    let mixed = client.call("agent_info", json!({ "measures": true, "agent": "fake" }));
    assert_eq!(mixed["isError"], true, "{mixed}");
    assert!(texts(&mixed).0.contains("alone"));
}

fn with_quota(client: &mut Client, agent: &str) -> Value {
    let pick = json!({ "best": "coding_agent", "agents": [agent], "min": { "quota": 0 } });
    client.json("agent_info", json!({ "pick": pick, "limit": 1 }))
}

#[test]
fn the_best_models_are_listed_shortly() {
    let mut client = Client::with_tasks();
    let agents = ["v1", "fake", "many", "broken"];
    let pick = json!({ "best": "coding_agent", "agents": agents });
    let mut list = client.json("agent_info", json!({ "pick": pick, "limit": 2 }));
    let broken = list["left_out"]["broken"].take();
    assert!(
        broken.as_str().unwrap().contains("not available"),
        "{broken}"
    );
    let model = |agent: &str| {
        json!({
            "agent": agent, "model": "large", "vendor": "maker",
            "values": { "coding_agent": 60 },
        })
    };
    let source = "Indexes: Artificial Analysis (https://artificialanalysis.ai) via OpenRouter; \
        small differences mean little.";
    // Without a quota lookup the order in agents.json breaks the tie.
    let expected = json!({
        "models": [model("fake"), model("v1")], "more": 1, "left_out": { "broken": null },
        "sources": [source],
    });
    assert_eq!(list, expected);

    let pick = json!({ "best": "coding_agent", "agents": ["fake"], "all_values": true });
    let list = client.json("agent_info", json!({ "pick": pick }));
    assert_eq!(
        list["models"][0]["values"],
        json!({
            "coding_agent": 60, "legal": 7.5, "webapps": 1200, "price": 9.25, "speed": 75
        })
    );
    assert_eq!(
        list["sources"],
        json!([
            "Elo: Design Arena (https://www.designarena.ai) via OpenRouter.",
            source,
            "Price: mean of base input and output USD per million tokens from models.dev.",
            "Speed: percent of the models on OpenRouter that are slower there."
        ])
    );
}

#[test]
fn only_a_quota_limit_asks_for_fresh_quota() {
    let mut client = Client::with_tasks();
    let pick = json!({ "best": "-price", "agents": ["quota"], "min": { "coding_agent": 60 } });
    let list = client.json("agent_info", json!({ "pick": pick }));
    assert_eq!(list["models"][0]["values"]["price"], 9.25);
    assert!(list["models"][0]["values"].get("quota").is_none());
    let (_, about) = client.finish("hello", json!({ "agent": null, "pick": pick }));
    assert!(!about.contains("quota 90"), "{about}");
    let mut quota = || {
        let found = with_quota(&mut client, "quota")["models"][0].take();
        let is_old = found["quota_is_old"] == true;
        (found["values"]["quota"].as_i64().unwrap(), is_old)
    };
    // Neither the connection nor the two picks used a quota request.
    assert_eq!(quota(), (90, false));
    assert_eq!(quota(), (80, false));
    assert_eq!(quota(), (70, false));
    assert_eq!(quota(), (60, false));
    assert_eq!(quota(), (60, true));

    // A cached value can break ties, but only belongs in an answer that asks for it.
    let list = client.json("agent_info", json!({ "pick": pick }));
    let model = &list["models"][0];
    assert_eq!(
        model["values"],
        json!({ "price": 9.25, "coding_agent": 60 })
    );
    assert!(model.get("quota_is_old").is_none());
    let mut all = pick;
    all["all_values"] = json!(true);
    let list = client.json("agent_info", json!({ "pick": all }));
    assert_eq!(list["models"][0]["values"]["quota"], 60);
    assert_eq!(list["models"][0]["quota_is_old"], true);
}

#[test]
fn an_agent_that_tells_its_quota_only_in_a_session_gets_one() {
    let mut client = Client::with_tasks();
    for left in [90, 80] {
        let list = with_quota(&mut client, "in-session");
        assert_eq!(list["models"][0]["values"]["quota"], left, "{list}");
    }
}

#[test]
fn antigravity_is_asked_for_its_quota_beside_acp() {
    let folder = folder();
    let agy = format!("agy{}", std::env::consts::EXE_SUFFIX);
    let agy = folder.path().join(agy);
    std::fs::copy(example("fake_agent"), &agy).unwrap();
    let source = json!({ "type": "custom", "command": agy, "args": ["acp"] });
    let agents = json!({ "agents": [{ "id": "gemini", "name": "Gemini", "source": source }] });
    std::fs::write(folder.path().join("agents.json"), agents.to_string()).unwrap();
    let mut client = Client::start_in(&folder, can_all(), &[]);
    // The other pool is used up, but it is for another model.
    let pick = json!({ "best": "coding_agent", "agents": ["gemini"] });
    let list = client.json("agent_info", json!({ "pick": pick }));
    assert!(list["models"][0]["values"].get("quota").is_none());
    let list = with_quota(&mut client, "gemini");
    assert_eq!(list["models"][0]["values"]["quota"], 75, "{list}");
    let (text, _) = texts(&client.call("agent_info", json!({})));
    let list: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(list["agents"][0]["quota"][0]["label"], "Some Models");
}

/// To ask the best of `fake` and `other`.
fn best_of_two() -> Value {
    json!({ "agent": null, "pick": { "best": "coding_agent", "agents": ["fake", "other"] } })
}

#[test]
fn the_next_agent_is_asked_if_the_picked_one_fails() {
    let mut client = Client::with_tasks();
    let (answer, about) = client.finish("others fail", best_of_two());
    assert_eq!(answer, "done");
    let about: Vec<&str> = about.lines().collect();
    assert!(about[1].starts_with("picked: other with the model medium"));
    let failed = "failed before: fake with the model large (coding_agent 60): \
        out of quota, session session-1";
    assert_eq!(about[2], failed);

    // Not the same agent with another model, and all are told of if nobody has an answer.
    let task = client.start("fail", best_of_two());
    let result = client.wait(&task)["result"].take();
    let (_, about) = texts(&result);
    assert_eq!(result["isError"], true, "{result}");
    assert!(about.contains("picked: other with") && about.contains("stopped early: error"));
    assert_eq!(about.matches("\nfailed before: ").count(), 1, "{about}");
    let mut wrong_mode = best_of_two();
    wrong_mode["options"] = json!({ "mode": "none" });
    let error = client.failure("hello", wrong_mode);
    assert!(error.starts_with("Picked other with the model medium"));
    assert_eq!(error.matches("\nfailed before: fake with").count(), 1);
}

#[test]
fn nobody_goes_on_where_an_agent_may_have_changed_something() {
    let mut client = Client::with_tasks();
    repository(&client.folder);
    let task = client.start("act and others fail", best_of_two());
    let result = client.wait(&task)["result"].take();
    let (_, about) = texts(&result);
    assert_eq!(result["isError"], true, "{result}");
    assert!(about.contains("picked: fake with"), "{about}");
    assert!(!about.contains("failed before"), "{about}");

    // In a worktree of its own it is in nobody's way.
    let mut apart = best_of_two();
    apart["worktree"] = json!(true);
    apart["cwd"] = json!(client.folder.path().join("project"));
    let (answer, about) = client.finish("act and others fail", apart.clone());
    assert_eq!(answer, "done");
    assert!(about.contains("failed before: fake with"), "{about}");
    assert!(!about.contains("its worktree is"), "{about}");

    // What a crashed one has left there is not forgotten.
    let (answer, about) = client.finish("edit and others crash", apart);
    assert_eq!(answer, "done");
    let (_, folder) = about.split_once(", its worktree is ").expect(&about);
    let folder = Path::new(folder.lines().next().unwrap());
    assert!(folder.join("new.txt").exists(), "{about}");
}

#[test]
fn the_best_model_is_asked() {
    let mut client = Client::with_tasks();
    let pick =
        json!({ "best": "coding_agent", "min": { "quota": 50 }, "not_agents": ["in-session"] });
    let more = json!({ "agent": null, "pick": pick, "options": { "mode": "read-only" } });
    let (answer, about) = client.finish("hello", more);
    assert_eq!(answer, "hello (prompt 1, large, read-only)");
    let about: Vec<&str> = about.lines().collect();
    let [session, picked, left_out, source] = about.as_slice() else {
        panic!("{about:?}");
    };
    // The model is the same everywhere, but `quota` has more left.
    let expected = "picked: quota with the model large (coding_agent 60, quota 90 % left)";
    assert_eq!((*session, *picked), ("session: session-1", expected));
    assert!(left_out.contains("v1 (tells no quota)"), "{left_out}");
    assert!(source.contains("Artificial Analysis"), "{source}");
    let more = json!({ "agent": "quota", "session": "session-1" });
    assert_eq!(
        client.finish("again", more).0,
        "again (prompt 2, large, read-only)"
    );
}

#[test]
fn all_values_expands_the_structured_answer_but_keeps_the_picked_line_short() {
    let mut client = Client::with_tasks();
    for all in [false, true] {
        let pick = json!({
            "best": "coding_agent", "min": { "legal": 5 }, "max": { "price": 10 },
            "agents": ["fake"], "all_values": all,
        });
        let more = json!({ "agent": null, "pick": pick, "schema": count() });
        let task = client.start("answer\n{\"count\": 2}", more);
        let result = client.wait(&task)["result"].take();
        let fields = &result["structuredContent"];
        let mut expected = json!({ "coding_agent": 60, "legal": 7.5, "price": 9.25 });
        if all {
            expected["speed"] = json!(75);
            expected["webapps"] = json!(1200);
        }
        assert_eq!(fields["values"], expected, "{result}");
        let about = texts(&result).1;
        let picked = fields["picked"].as_str().unwrap();
        assert!(about.ends_with(picked), "{about}");
        assert_eq!(
            picked.lines().next(),
            Some("picked: fake with the model large (coding_agent 60, legal 7.5, price 9.25)")
        );
        assert_eq!(picked.lines().count(), if all { 5 } else { 3 });
    }
}

#[test]
fn a_pick_that_can_not_be_met_asks_nobody() {
    let mut client = Client::with_tasks();
    let best = json!({ "best": "coding_agent", "agents": ["fake", "v1"] });
    let with = |key: &str, value: Value| {
        let mut pick = best.clone();
        pick[key] = value;
        json!({ "agent": null, "pick": pick })
    };
    let mut two = with("agents", json!(["fake"]));
    two["agent"] = json!("fake");
    let mut in_session = with("agents", json!(["fake"]));
    in_session["session"] = json!("session-1");
    let mut with_model = with("agents", json!(["fake"]));
    with_model["options"] = json!({ "model": "small" });
    let mut wrong_mode = with("agents", json!(["fake"]));
    wrong_mode["options"] = json!({ "mode": "none" });
    for (more, hint) in [
        (
            with("min", json!({ "quota": 60 })),
            "\nfake: 58 % of its quota left\nv1: tells no quota",
        ),
        (
            with("not_vendor", json!(["Maker"])),
            "fake: only has models of makers",
        ),
        (with("not_vendor", json!(["marker"])), "Known: maker"),
        (
            with("best", json!("code")),
            "indexes: coding_agent, legal; categories",
        ),
        (with("max", json!({ "price": 9 })), "price is 9.25 at least"),
        (with("max", json!({ "cost": 9 })), "Known: speed, price"),
        (with("not_agents", json!(["nobody"])), "no agent `nobody`"),
        (with("not_agents", json!(["fake", "v1"])), "leave no agent"),
        (json!({ "agent": null }), "Say who"),
        (two, "either `agent` or `pick`"),
        (in_session, "belongs to one agent"),
        (with_model, "leave `model` out"),
    ] {
        let task = client.start("hello", more);
        let state = client.wait(&task);
        assert_eq!(state["result"]["isError"], true, "{state}");
        let error = texts(&state["result"]).0;
        assert!(error.contains(hint), "{error}");
    }
    // None of them has got to a session.
    assert_eq!(client.finish("hello", json!({})).1, "session: session-1");

    let task = client.start("hello", wrong_mode);
    let error = texts(&client.wait(&task)["result"]).0;
    assert!(
        error.starts_with("Picked fake") && error.contains("read-only"),
        "{error}"
    );
}

#[test]
fn files_are_attached_as_the_agent_takes_them() {
    let mut client = Client::with_tasks();
    let folder = client.folder.path().to_owned();
    for name in ["a.png", "b.wav", "c.mp4"] {
        std::fs::write(folder.join(name), "x").unwrap();
    }
    // One absolute, the others in the folder the agent works in.
    let files = json!({ "files": [folder.join("a.png"), "b.wav", "c.mp4"] });
    let sent = "image image/png, resource_link audio/wav, resource_link video/mp4";
    assert_eq!(client.finish("files", files).0, sent);

    let missing = client.finish("files", json!({ "files": ["d.png"] })).0;
    assert!(missing.contains("d.png"), "{missing}");
}

#[test]
fn a_session_keeps_its_context_and_options() {
    let mut client = Client::with_tasks();
    let options = json!({ "options": { "mode": "read-only", "model": "large" } });
    let first = client.finish("hello", options);
    assert_eq!(first.0, "hello (prompt 1, large, read-only)");
    assert_eq!(first.1, "session: session-1");
    let second = client.finish("again", json!({ "session": "session-1" }));
    assert_eq!(second.0, "again (prompt 2, large, read-only)");
    let other = client.finish("new", json!({}));
    assert_eq!(other.0, "new (prompt 1, small, edit)");
    assert_eq!(other.1, "session: session-2");
}

#[test]
fn a_session_of_an_earlier_process_is_opened_again() {
    let mut client = Client::with_tasks();
    let stored = client.finish("hello", json!({ "session": "stored" }));
    assert_eq!(stored.0, "hello (prompt 1, small, edit)");
    let task = client.start("hello", json!({ "session": "unknown" }));
    let state = client.wait(&task);
    assert_eq!(state["result"]["isError"], true, "{state}");
    assert!(texts(&state["result"]).0.contains("unknown"), "{state}");
}

#[test]
fn a_profile_brings_meta_and_a_prompt_lays_its_own_over_it() {
    let folder = folder();
    let source = json!({ "type": "custom", "command": example("fake_agent"), "args": [] });
    let meta = json!({ "fake": { "options": { "tools": ["Read"], "depth": 2 } }, "clean": true });
    let agents = json!({ "agents": [
        { "id": "fake", "name": "The fake", "source": source, "meta": meta },
    ] });
    std::fs::write(folder.path().join("agents.json"), agents.to_string()).unwrap();
    let mut client = Client::start_in(&folder, can_all(), &[]);
    let (answer, _) = client.finish("meta", json!({}));
    assert_eq!(serde_json::from_str::<Value>(&answer).unwrap(), meta);
    // Objects are merged, a list of the prompt replaces the profile's.
    let own = json!({ "fake": { "options": { "tools": ["Edit"] } }, "more": 1 });
    let both = json!({
        "fake": { "options": { "tools": ["Edit"], "depth": 2 } }, "clean": true, "more": 1,
    });
    let (answer, _) = client.finish("meta", json!({ "meta": own }));
    assert_eq!(serde_json::from_str::<Value>(&answer).unwrap(), both);
    let (text, _) = texts(&client.call("agent_info", json!({ "agent": "fake" })));
    let list: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(list["agents"][0]["meta"], meta, "{list}");
}

#[test]
fn meta_goes_to_the_agent_as_it_is_when_a_session_is_opened() {
    let mut client = Client::with_tasks();
    let meta = json!({ "fake": { "options": { "tools": ["Read"], "depth": 2 } } });
    for session in [None, Some("stored")] {
        let (answer, _) = client.finish("meta", json!({ "meta": meta, "session": session }));
        assert_eq!(serde_json::from_str::<Value>(&answer).unwrap(), meta);
    }
    let task = client.start("meta", json!({ "meta": meta, "session": "stored" }));
    let state = client.wait(&task);
    assert_eq!(state["result"]["isError"], true, "{state}");
    let (error, _) = texts(&state["result"]);
    assert!(
        error.contains("only counts when a session is opened"),
        "{error}"
    );
    assert_eq!(client.finish("meta", json!({})).0, "null");
}

#[test]
fn a_prompt_does_not_run_with_other_options_than_asked_for() {
    let mut client = Client::with_tasks();
    for (options, hint) in [
        (json!({ "mode": "readonly" }), "edit, read-only"),
        (json!({ "effort": "high" }), "model, mode"),
    ] {
        let task = client.start("hello", json!({ "options": options }));
        let state = client.wait(&task);
        assert_eq!(state["result"]["isError"], true, "{state}");
        assert!(texts(&state["result"]).0.contains(hint), "{state}");
    }
}

#[test]
fn a_turn_that_ends_with_an_error_is_one() {
    let mut client = Client::with_tasks();
    let task = client.start("fail", json!({}));
    let state = client.wait(&task);
    assert_eq!(state["result"]["isError"], true, "{state}");
    let about = texts(&state["result"]).1;
    assert_eq!(
        about,
        "session: session-1\nstopped early: error: out of quota"
    );
}

#[test]
fn a_turn_can_be_over_before_the_prompt_is_answered() {
    let mut client = Client::with_tasks();
    assert_eq!(client.finish("short", json!({})).0, "done");
    let more = json!({ "session": "session-1" });
    assert_eq!(client.finish("short", more).0, "done");
}

#[test]
fn a_question_without_a_session_reaches_the_user() {
    let mut client = Client::with_tasks();
    let task = client.start("form", json!({}));
    let state = client.wait(&task);
    assert_eq!(state["status"], "input_required", "{state}");
    let key = state["inputRequests"].as_object().unwrap().keys().next();
    let answer = json!({ key.unwrap(): { "action": "accept", "content": { "name": "this" } } });
    client.request(
        "tasks/update",
        json!({ "taskId": task, "inputResponses": answer }),
    );
    let state = client.wait(&task);
    assert_eq!(texts(&state["result"]).0, "answer: \"this\"", "{state}");
}

#[test]
fn when_the_client_goes_the_turn_is_cancelled() {
    let mut client = Client::with_tasks();
    client.finish("hello", json!({}));
    client.start("hang", json!({ "session": "session-1" }));
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-1");
    // The turn runs once another prompt is refused.
    let busy = client.finish("hello", json!({ "session": "session-1" }));
    assert!(busy.0.contains("busy"), "{busy:?}");
    drop(client.stdin.take());
    assert!(client.server.wait().unwrap().success());
    let cancelled = client.folder.path().join("cancelled");
    assert_eq!(std::fs::read_to_string(cancelled).unwrap(), "session-1");
}

#[test]
fn a_permission_is_the_users_to_give() {
    let mut client = Client::with_tasks();
    for (action, content, outcome) in [
        ("accept", json!({ "decision": "yes" }), "yes"),
        ("decline", Value::Null, "no"),
    ] {
        let task = client.start("permission", json!({}));
        let state = client.wait(&task);
        assert_eq!(state["status"], "input_required", "{state}");
        let (key, question) = state["inputRequests"]
            .as_object()
            .and_then(|requests| requests.iter().next())
            .unwrap();
        let message = &question["params"]["message"];
        let cwd = client.folder.path().display();
        let expected = format!(
            "The fake asks for permission: Run command?\nClean up\nrm -rf build\n\n\
             In {cwd}, for: permission"
        );
        assert_eq!(message, &expected);
        let answer = json!({ key: { "action": action, "content": content } });
        client.request(
            "tasks/update",
            json!({ "taskId": task, "inputResponses": answer }),
        );
        let state = client.wait(&task);
        let expected = format!("permission: {outcome}");
        assert_eq!(texts(&state["result"]).0, expected, "{state}");
    }
}

#[test]
fn without_a_user_to_ask_the_answer_is_no() {
    let mut client = Client::new(json!({}));
    let result = client.ask("permission", json!({}));
    assert_eq!(texts(&result).0, "permission: no", "{result}");
}

#[test]
fn a_cancelled_task_cancels_the_turn_and_leaves_the_session() {
    let mut client = Client::with_tasks();
    let (_, about) = client.finish("hello", json!({}));
    assert_eq!(about, "session: session-1");
    let more = json!({ "session": "session-1" });
    let task = client.start("hang", more.clone());
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-1");
    let busy = client.start("hello", more.clone());
    let busy = client.wait(&busy);
    assert!(texts(&busy["result"]).0.contains("busy"), "{busy}");

    client.request("tasks/cancel", json!({ "taskId": task }));
    assert_eq!(client.wait(&task)["status"], "cancelled");
    let start = Instant::now();
    let answer = loop {
        // The agent needs a moment to stop.
        let (answer, _) = client.finish("still there?", more.clone());
        if !answer.contains("busy") {
            break answer;
        }
        assert!(start.elapsed() < PATIENCE, "{answer}");
    };
    assert_eq!(answer, "still there? (prompt 3, small, edit)");
}

/// A turn of `agent` that hangs in a session, and what a prompt needs to get there.
fn hang(client: &mut Client, agent: &str) -> (String, Value) {
    let task = client.start("hang", json!({ "agent": agent }));
    client.overview_when(|overview| overview["prompts"][0]["session"].is_string());
    let session = client.overview()["prompts"][0]["session"].clone();
    (task, json!({ "agent": agent, "session": session }))
}

fn with_delivery(more: &Value, delivery: &str) -> Value {
    let mut more = more.clone();
    more["delivery"] = json!(delivery);
    more
}

#[test]
fn an_agent_can_be_steered_while_it_works() {
    // One with the extension for it, and one that takes any prompt.
    for agent in ["fake", "claude"] {
        let mut client = Client::with_tasks();
        let (task, more) = hang(&mut client, agent);
        let steer = with_delivery(&more, "steer");
        for prompt in ["mind the tests", "wrap up"] {
            let (said, about) = client.finish(prompt, steer.clone());
            assert!(said.contains("in the turn that runs"), "{said}");
            assert_eq!(about, "session: session-1\ndelivered: steered");
            if prompt == "mind the tests" {
                let prompts = client.overview()["prompts"].clone();
                assert_eq!(prompts[0]["steered"][0]["prompt"], prompt, "{prompts}");
                assert_eq!(prompts.as_array().unwrap().len(), 1, "{prompts}");
            }
        }
        let answer = texts(&client.wait(&task)["result"]).0;
        assert_eq!(answer, "Heard: mind the tests. Heard: wrap up.", "{agent}");
        // Nothing runs: a prompt like any other.
        let (answer, _) = client.finish("hello", steer);
        assert_eq!(answer, "hello (prompt 2, small, edit)", "{agent}");
    }
}

#[test]
fn a_steer_that_comes_late_belongs_to_its_turn_all_the_same() {
    for late in ["too late", "barely late"] {
        let mut client = Client::with_tasks();
        let (task, more) = hang(&mut client, "claude");
        let next = client.start("hello", with_delivery(&more, "queue"));
        let (_, about) = client.finish(late, with_delivery(&more, "steer"));
        assert_eq!(about, "session: session-1\ndelivered: steered", "{late}");
        // Whoever has asked first gets all of it, and the next one nothing of it.
        let answer = texts(&client.wait(&task)["result"]).0;
        assert_eq!(answer, format!("{late} (prompt 2, small, edit)"));
        let answer = texts(&client.wait(&next)["result"]).0;
        assert_eq!(answer, "hello (prompt 3, small, edit)", "{late}");
    }
}

#[test]
fn an_agent_that_waits_for_an_answer_is_not_steered() {
    let mut client = Client::with_tasks();
    let task = client.start("permission", json!({}));
    client.overview_when(|overview| overview["prompts"][0]["waits_for_answer"] == true);
    let steer = json!({ "session": "session-1", "delivery": "steer" });
    let refused = client.failure("mind the tests", steer);
    assert!(refused.contains("at this point of its turn"), "{refused}");
    client.request("tasks/cancel", json!({ "taskId": task }));
    assert_eq!(client.wait(&task)["status"], "cancelled");
}

#[test]
fn prompts_wait_for_a_session_in_order() {
    let mut client = Client::with_tasks();
    // Also for an agent that can't be steered.
    let (task, more) = hang(&mut client, "v1");
    let steer = with_delivery(&more, "steer");
    let refused = client.failure("wrap up", steer.clone());
    assert!(refused.contains("The v1 takes no prompts"), "{refused}");
    assert!(client.failure("hello", more.clone()).contains("`delivery"));

    let queue = with_delivery(&more, "queue");
    let mut waiting = Vec::new();
    for (index, prompt) in ["one", "two", "three"].iter().enumerate() {
        waiting.push(client.start(prompt, queue.clone()));
        let overview =
            client.overview_when(|overview| overview["prompts"][index + 1]["queued"] == true);
        assert_eq!(overview["prompts"][index + 1]["prompt"], *prompt);
    }
    // One is taken back; the end of the first is the next one's turn.
    client.request("tasks/cancel", json!({ "taskId": waiting[1] }));
    assert_eq!(client.wait(&waiting[1])["status"], "cancelled");
    let session = more["session"].clone();
    let cancel = json!({ "agent": "v1", "session": session });
    client.call("cancel_prompt", cancel);
    assert!(texts(&client.wait(&task)["result"]).0.contains("cancelled"));
    let one = texts(&client.wait(&waiting[0])["result"]).0;
    let three = texts(&client.wait(&waiting[2])["result"]).0;
    assert!(one.starts_with("one (prompt 2"), "{one}");
    assert!(three.starts_with("three (prompt 3"), "{three}");
}

#[test]
fn delivery_has_to_fit() {
    let mut client = Client::with_tasks();
    let steer = json!({ "delivery": "steer" });
    assert!(client.failure("hello", steer).contains("for a `session`"));
    let (_, about) = client.finish("hello", json!({}));
    assert_eq!(about, "session: session-1");
    for (name, value) in [
        ("options", json!({ "mode": "edit" })),
        ("schema", json!({ "type": "string" })),
        ("meta", json!({ "a": 1 })),
        ("worktree", json!(true)),
    ] {
        let mut more = json!({ "session": "session-1", "delivery": "steer" });
        more[name] = value;
        let error = client.failure("hello", more);
        assert!(error.contains("no turn of its own"), "{error}");
    }
}

#[test]
fn a_v1_agent_works_like_a_v2_agent() {
    let mut client = Client::with_tasks();
    client.call("agent_info", json!({}));
    for agent in ["v1", "v1-echo"] {
        let options = json!({ "mode": "read-only", "model": "large" });
        let more = json!({ "agent": agent, "options": options });
        let (answer, about) = client.finish("hello", more);
        // The session that `agent_info` read the options from is deleted.
        assert_eq!(answer, "hello (prompt 1, large, read-only, 1 open)");
        assert_eq!(about, "session: session-2");
        let more = json!({ "agent": agent, "session": "session-2" });
        let (answer, _) = client.finish("again", more);
        assert_eq!(answer, "again (prompt 2, large, read-only, 1 open)");
    }
}

#[test]
fn a_v1_agent_opens_an_earlier_session() {
    let mut client = Client::with_tasks();
    let (answer, _) = client.finish("hello", json!({ "agent": "v1", "session": "stored" }));
    assert_eq!(answer, "hello (prompt 1, small, edit, 1 open)");
    let task = client.start("hello", json!({ "agent": "v1", "session": "unknown" }));
    let state = client.wait(&task);
    assert_eq!(state["result"]["isError"], true, "{state}");
}

#[test]
fn a_v1_agents_failed_prompt_is_an_error() {
    let mut client = Client::with_tasks();
    let task = client.start("fail", json!({ "agent": "v1" }));
    let state = client.wait(&task);
    assert_eq!(state["result"]["isError"], true, "{state}");
    assert_eq!(
        texts(&state["result"]).1,
        "session: session-1\nstopped early: error: Internal error: out of quota"
    );
}

#[test]
fn a_v1_agents_permission_is_the_users_to_give() {
    let mut client = Client::with_tasks();
    for (action, content, outcome) in [
        ("accept", json!({ "decision": "yes" }), "yes"),
        ("decline", Value::Null, "no"),
    ] {
        let task = client.start("permission", json!({ "agent": "v1" }));
        let state = client.wait(&task);
        assert_eq!(state["status"], "input_required", "{state}");
        let requests = state["inputRequests"].as_object().unwrap();
        let (key, question) = requests.iter().next().unwrap();
        let message = question["params"]["message"].as_str().unwrap();
        let expected = "The v1 asks for permission: Clean up\nrm -rf build\n\nIn ";
        assert!(message.starts_with(expected), "{message}");
        let answer = json!({ key: { "action": action, "content": content } });
        client.request(
            "tasks/update",
            json!({ "taskId": task, "inputResponses": answer }),
        );
        let state = client.wait(&task);
        let expected = format!("permission: {outcome}");
        assert_eq!(texts(&state["result"]).0, expected, "{state}");
    }
}

#[test]
fn cancelling_a_v1_agent_leaves_the_session() {
    let mut client = Client::with_tasks();
    let more = json!({ "agent": "v1", "session": "session-1" });
    client.finish("hello", json!({ "agent": "v1" }));
    for prompt in ["hang", "permission"] {
        let task = client.start(prompt, more.clone());
        if prompt == "permission" {
            assert_eq!(client.wait(&task)["status"], "input_required");
        }
        client.request("tasks/cancel", json!({ "taskId": task }));
        assert_eq!(client.wait(&task)["status"], "cancelled");
        let start = Instant::now();
        while client.finish("ready?", more.clone()).0.contains("busy") {
            assert!(start.elapsed() < PATIENCE);
        }
    }
}

#[test]
fn an_agent_that_is_not_used_ends_and_its_sessions_go_on() {
    let mut client = Client::with_idle("0.2");
    let meta = json!({ "fake": { "tools": ["Read"] } });
    let options = json!({ "mode": "read-only", "model": "large" });
    let first = client.finish("pid", json!({ "meta": meta, "options": options }));
    assert_eq!(first.1, "session: session-1");
    client.wait_for_end_of_agents();

    let sub = client.folder.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    // The session is still that of its first folder.
    let more = json!({ "session": "session-1", "cwd": sub });
    let (answer, _) = client.finish("hello", more.clone());
    assert_eq!(answer, "hello (prompt 2, large, read-only)");
    client.wait_for_end_of_agents();
    let (answer, _) = client.finish("meta", more.clone());
    assert_eq!(serde_json::from_str::<Value>(&answer).unwrap(), meta);
    client.wait_for_end_of_agents();
    assert_ne!(client.finish("pid", more.clone()).0, first.0);

    client.wait_for_end_of_agents();
    let mut other = more.clone();
    other["meta"] = json!({});
    let error = client.failure("hello", other);
    assert!(
        error.contains("only counts when a session is opened"),
        "{error}"
    );
    let mut other = more;
    other["options"] = json!({ "model": "small" });
    let (answer, _) = client.finish("hello", other);
    assert_eq!(answer, "hello (prompt 5, small, read-only)");
}

#[test]
fn options_that_only_one_model_has_are_set_again_or_replaced() {
    let mut client = Client::with_idle("0.1");
    let options = json!({ "mode": "read-only", "model": "large" });
    client.finish("hello", json!({ "agent": "levels", "options": options }));
    for (options, expected) in [
        (json!({}), "hello (prompt 2, large, read-only)"),
        (json!({ "mode": "edit" }), "hello (prompt 3, large, edit)"),
        // This model has no modes.
        (json!({ "model": "small" }), "hello (prompt 4, small, edit)"),
    ] {
        client.wait_for_end_of_agents();
        let more = json!({ "agent": "levels", "session": "session-1", "options": options });
        assert_eq!(client.finish("hello", more).0, expected);
    }
}

#[test]
fn a_session_goes_on_after_a_crash_or_a_change_of_the_profile() {
    let mut client = Client::with_tasks();
    let options = json!({ "options": { "model": "large" } });
    client.finish("hello", options);
    // The caller has not set the mode, so it is the agent's to keep.
    let more = json!({ "session": "session-1" });
    client.failure("crash", more.clone());
    let (answer, _) = client.finish("hello", more.clone());
    assert_eq!(answer, "hello (prompt 3, large, edit)");

    let set = json!({ "session": "session-1", "options": { "mode": "edit" } });
    client.finish("careful", set);
    let (pid, _) = client.finish("pid", more.clone());
    let profiles = client.folder.path().join("agents.json");
    let text = std::fs::read_to_string(&profiles).unwrap();
    std::fs::write(&profiles, text.replace("The fake", "The changed")).unwrap();
    assert_ne!(client.finish("pid", more.clone()).0, pid);
    let (answer, _) = client.finish("hello", more);
    assert_eq!(answer, "hello (prompt 7, large, read-only)");
}

#[test]
fn an_agent_does_not_end_while_it_works() {
    let mut client = Client::with_idle("0.1");
    client.start("hang", json!({}));
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-1");
    std::thread::sleep(Duration::from_millis(500));
    let overview = client.overview();
    assert_eq!(overview["prompts"].as_array().unwrap().len(), 1);
    assert_eq!(overview["agents"], json!([{ "id": "fake" }]));

    let cancel = json!({ "agent": "The fake", "session": "session-1" });
    client.call("cancel_prompt", cancel);
    client.wait_for_end_of_agents();
}

#[test]
fn an_agent_that_can_not_open_sessions_again_keeps_its_process() {
    let mut client = Client::with_idle("0.1");
    client.call("agent_info", json!({ "agent": "forgets" }));
    client.wait_for_end_of_agents();
    let more = json!({ "agent": "forgets" });
    let (_, about) = client.finish("hello", more);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(client.overview()["agents"][0]["id"], "forgets");
    let session = about.strip_prefix("session: ").unwrap();
    let more = json!({ "agent": "forgets", "session": session });
    let (answer, _) = client.finish("hello", more);
    assert!(answer.starts_with("hello (prompt 2"), "{answer}");
}

#[test]
fn running_prompts_are_listed_and_can_be_cancelled() {
    let mut client = Client::with_tasks();
    assert_eq!(client.overview(), json!({ "prompts": [], "agents": [] }));
    let hang = client.start("hang", json!({}));
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-1");
    client.start("permission", json!({}));
    let mut overview =
        client.overview_when(|overview| overview["prompts"][1]["waits_for_answer"] == true);
    let first = overview["prompts"][0].as_object_mut().unwrap();
    assert!(first.remove("id").unwrap().is_u64());
    assert!(first.remove("seconds").unwrap().is_u64());
    assert!(first.remove("since").unwrap().as_str().unwrap().len() >= 20);
    let expected = json!({
        "agent": "fake", "session": "session-1", "client": "test", "cwd": client.folder.path(),
        "prompt": "hang",
    });
    assert_eq!(overview["prompts"][0], expected);
    assert_eq!(overview["prompts"][1]["session"], "session-2");
    assert_eq!(overview["agents"], json!([{ "id": "fake" }]));

    let mut cancel = |session: &str| {
        let cancel = json!({ "agent": "fake", "session": session });
        texts(&client.call("cancel_prompt", cancel)).0
    };
    assert!(cancel("session-3").contains("see `running_prompts`"));
    assert_eq!(
        cancel("session-1"),
        "Cancelled the prompt of `fake` in `session-1`."
    );
    let state = client.wait(&hang);
    let (error, _) = texts(&state["result"]);
    assert!(
        error.contains("session `session-1` can still be asked"),
        "{state}"
    );
    let cancelled = client.folder.path().join("cancelled");
    let start = Instant::now();
    while !cancelled.exists() {
        assert!(start.elapsed() < PATIENCE);
        std::thread::sleep(Duration::from_millis(20));
    }
    let overview = client.overview();
    assert_eq!(overview["prompts"].as_array().unwrap().len(), 1);
}

/// A running `agentpool-mcp serve`.
struct Shared {
    process: Child,
    folder: Folder,
}

impl Shared {
    fn start(folder: &Folder) -> Self {
        Self::start_with(folder, &[])
    }

    fn start_with(folder: &Folder, arguments: &[&str]) -> Self {
        let mut process = server(folder)
            .arg("serve")
            .args(arguments)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let stderr = process.stderr.take().unwrap();
        BufReader::new(stderr).read_line(&mut line).unwrap();
        assert!(line.starts_with("Serving the agents of"), "{line}");
        Self {
            process,
            folder: Rc::clone(folder),
        }
    }

    fn client(&self, name: &'static str) -> Client {
        let mut client = Client::start_in(&self.folder, can_all(), &[]);
        client.name = name;
        client
    }

    /// Say hello as a client would, but with `changes`. Returns all that the server says.
    fn greet(&self, changes: Value) -> String {
        let about = file_of_server(&self.folder).1;
        let mut hello = json!({ "token": about["token"], "version": about["version"] });
        for (key, value) in changes.as_object().unwrap() {
            hello[key] = value.clone();
        }
        let port = about["port"].as_u64().unwrap();
        let mut server = TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
        server.set_read_timeout(Some(PATIENCE)).unwrap();
        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let _ = server.write_all(format!("{hello}\n{list}\n").as_bytes());
        let mut said = String::new();
        // It may also reset the connection, as it does not read the second line.
        let _ = server.read_to_string(&mut said);
        said
    }

    fn end(&mut self) {
        assert!(self.process.wait().unwrap().success());
        let folders = state_folders(&self.folder);
        assert!(
            !folders
                .iter()
                .any(|folder| find_file_of_server(folder).is_some())
        );
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn state_folders(folder: &Folder) -> [PathBuf; 2] {
    // The second is macOS's.
    ["agentpool-rs", "Library/Application Support/agentpool-rs"]
        .map(|path| folder.path().join(path))
}

fn find_file_of_server(folder: &Path) -> Option<PathBuf> {
    let files = std::fs::read_dir(folder).ok()?;
    let mut files = files.map(|file| file.unwrap().path());
    files.find(|file| file.extension().is_some_and(|end| end == "json"))
}

/// Where the shared server says how to find it, and what.
fn file_of_server(folder: &Folder) -> (PathBuf, Value) {
    let folders = state_folders(folder);
    let mut files = folders
        .iter()
        .filter_map(|folder| find_file_of_server(folder));
    let file = files.next().expect("a file");
    let about = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    (file, about)
}

#[test]
fn clients_share_the_agents_but_not_their_tasks() {
    let shared = Shared::start(&folder());
    let (mut one, mut two) = (shared.client("one"), shared.client("two"));
    let (pid, _) = one.finish("pid", json!({}));
    assert_eq!(two.finish("pid", json!({})).0, pid);

    let task = one.start("permission", json!({}));
    let state = one.wait(&task);
    assert_eq!(state["status"], "input_required", "{state}");
    let foreign = two.message("tasks/get", json!({ "taskId": task }));
    assert!(foreign.get("error").is_some(), "{foreign}");
    let prompt = two.overview()["prompts"][0].take();
    assert_eq!(
        (&prompt["client"], &prompt["waits_for_answer"]),
        (&json!("one"), &json!(true))
    );
    let key = state["inputRequests"].as_object().unwrap().keys().next();
    let answer = json!({ key.unwrap(): { "action": "accept", "content": { "decision": "yes" } } });
    one.request(
        "tasks/update",
        json!({ "taskId": task, "inputResponses": answer }),
    );
    let state = one.wait(&task);
    assert_eq!(texts(&state["result"]).0, "permission: yes", "{state}");

    // Who leaves takes only their own prompts with them.
    one.start("hang", json!({ "session": "session-1" }));
    two.overview_when(|overview| overview["prompts"][0]["session"] == "session-1");
    let task = two.start("permission", json!({ "session": "session-2" }));
    drop(one.stdin.take());
    assert!(one.server.wait().unwrap().success());
    two.overview_when(|overview| {
        let prompts = overview["prompts"].as_array().unwrap();
        prompts.len() == 1 && prompts[0]["client"] == "two"
    });
    assert_eq!(two.wait(&task)["status"], "input_required");
    assert_eq!(two.finish("pid", json!({})).0, pid);
    let mut three = shared.client("three");
    let more = json!({ "session": "session-1" });
    three.overview_when(|overview| overview["agents"] == json!([{ "id": "fake" }]));
    let start = Instant::now();
    while three.finish("pid", more.clone()).0 != pid {
        assert!(start.elapsed() < PATIENCE);
    }
}

#[test]
fn only_one_shared_server_runs_for_the_same_agents() {
    let folder = folder();
    let shared = Shared::start(&folder);
    let second = server(&folder).arg("serve").output().unwrap();
    assert!(!second.status.success());
    let error = String::from_utf8(second.stderr).unwrap();
    let process = format!("process {}", shared.process.id());
    assert!(
        error.contains("runs already") && error.contains(&process),
        "{error}"
    );

    // While the first one ends, the next one waits.
    shared.client("one").finish("hello", json!({}));
    let (file, _) = file_of_server(&folder);
    shared.greet(json!({ "stop": true }));
    while file.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    Shared::start(&folder)
        .client("two")
        .finish("hello", json!({}));
}

#[test]
fn nobody_gets_in_without_the_token() {
    let mut shared = Shared::start(&folder());
    let (file, about) = file_of_server(&shared.folder);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let _ = file;
    assert_eq!(shared.greet(json!({ "token": "wrong" })), "");
    assert_eq!(shared.greet(json!({ "token": "wrong", "stop": true })), "");
    // Another version is only told who is there.
    let welcome = json!({ "proof": about["proof"], "version": about["version"] });
    let said = shared.greet(json!({ "version": "0.0.1" }));
    assert_eq!(serde_json::from_str::<Value>(&said).unwrap(), welcome);
    // The server is still there, for one that knows it.
    let mut client = shared.client("one");
    client.finish("hello", json!({}));
    let said = shared.greet(json!({ "stop": true, "version": "0.0.1" }));
    assert_eq!(serde_json::from_str::<Value>(&said).unwrap(), welcome);
    shared.end();
}

#[test]
fn a_client_works_alone_if_no_shared_server_fits() {
    let folder = folder();
    let mut shared = Shared::start(&folder);
    let mut inside = shared.client("inside");
    let (pid, _) = inside.finish("pid", json!({}));
    let mut alone = Client::start_in(&folder, can_all(), &["--alone"]);
    assert_ne!(alone.finish("pid", json!({})).0, pid);

    let (file, about) = file_of_server(&folder);
    let is_alone = |change: &str, value: Value| {
        let mut other = about.clone();
        other[change] = value;
        std::fs::write(&file, other.to_string()).unwrap();
        let mut client = shared.client("alone");
        assert_ne!(client.finish("pid", json!({})).0, pid, "{change}");
        assert_eq!(
            client.overview()["agents"],
            json!([{ "id": "fake", "idle_seconds": 0 }])
        );
    };
    is_alone("version", json!("0.0.1"));
    is_alone("token", json!("wrong"));
    // A program that says something else, or nothing at all.
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = other.local_addr().unwrap().port();
    let program = std::thread::spawn(move || {
        let (mut client, _) = other.accept().unwrap();
        let _ = client.write_all(b"{\"proof\": \"wrong\"}\n");
        let _silent = other.accept().unwrap();
        // Until the client has given up.
        let _ = client.read_to_end(&mut Vec::new());
        std::thread::sleep(Duration::from_secs(3));
    });
    is_alone("port", json!(port));
    is_alone("port", json!(port));
    program.join().unwrap();

    std::fs::write(&file, about.to_string()).unwrap();
    assert_eq!(shared.client("inside").finish("pid", json!({})).0, pid);
    // Killed, it leaves its file.
    shared.process.kill().unwrap();
    shared.process.wait().unwrap();
    assert!(file.exists());
    assert_ne!(shared.client("alone").finish("pid", json!({})).0, pid);
    Shared::start(&folder)
        .client("inside")
        .finish("pid", json!({}));
}

#[test]
fn when_the_shared_server_ends_so_do_its_agents_and_clients() {
    let mut shared = Shared::start(&folder());
    let mut client = shared.client("one");
    let (pid, _) = client.finish("pid", json!({}));
    client.start("hang", json!({}));
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-2");
    let is_there = |process: &str| {
        let kill = Command::new("kill").args(["-0", process]).output();
        kill.unwrap().status.success()
    };
    if cfg!(unix) {
        assert!(is_there(&pid));
        let server = shared.process.id().to_string();
        assert!(Command::new("kill").arg(server).status().unwrap().success());
    } else {
        shared.greet(json!({ "stop": true }));
    }
    shared.end();
    assert!(!client.server.wait().unwrap().success());
    assert!(cfg!(windows) || !is_there(&pid));
}

#[test]
fn the_app_sees_what_runs_and_can_cancel_and_stop_it() {
    let mut shared = Shared::start(&folder());
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();
    assert_eq!(app.overview().unwrap(), Default::default());
    let mut client = shared.client("one");
    let task = client.start("hang", json!({}));
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-1");
    let overview = app.overview().unwrap();
    let prompt = &overview.prompts[0];
    assert_eq!((&*prompt.agent, &*prompt.prompt), ("fake", "hang"));
    assert_eq!(prompt.client.as_deref(), Some("one"));
    assert_eq!(overview.agents[0].idle_seconds, None);

    let unknown = app.cancel("fake", "session-2").unwrap_err();
    assert!(unknown.to_string().contains("No prompt runs"), "{unknown}");
    app.cancel("fake", "session-1").unwrap();
    assert_eq!(client.wait(&task)["result"]["isError"], true);
    app.stop().unwrap();
    shared.end();
    assert!(!app.is_there());
}

#[test]
fn an_agent_works_in_a_worktree_and_its_changes_are_told() {
    let mut client = Client::with_idle("0.2");
    let repo = repository(&client.folder);
    std::fs::write(repo.join("a.txt"), "mine\n").unwrap();
    std::fs::write(repo.join("mine.txt"), "mine\n").unwrap();
    git(
        &repo,
        &[
            "stash",
            "push",
            "--quiet",
            "mine.txt",
            "--include-untracked",
        ],
    );
    let state = |repo: &Path| {
        let index = std::fs::read(repo.join(".git/index")).unwrap();
        let shown = ["status", "stash list", "branch --all"]
            .map(|show| git(repo, &show.split(' ').collect::<Vec<_>>()));
        (index, shown)
    };
    let before = state(&repo);

    let more = json!({ "cwd": repo, "worktree": true });
    let (answer, about) = client.finish("edit", more);
    assert_eq!(answer, "done");
    let folder = worktree_of(&about);
    assert_eq!(worktrees(&repo).len(), 1);
    assert!(!folder.starts_with(&repo) && folder.join("new.txt").exists());
    assert!(!about.contains("commits"), "{about}");
    for expected in [
        "\n first\n+changed\n",
        "+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n",
        "project were not in it.",
    ] {
        assert!(about.contains(expected), "{about}");
    }

    // In the same one, also in a new process and from another folder.
    client.wait_for_end_of_agents();
    let cwd = client.folder.path().to_owned();
    let more = json!({ "session": "session-1", "cwd": cwd, "worktree": true });
    let (_, about) = client.finish("commit", more.clone());
    assert_eq!(worktree_of(&about), folder);
    assert!(about.contains(" Change a\ndiff"), "{about}");
    assert!(about.contains("+changed\n+changed\n"), "{about}");
    let (answer, _) = client.finish("where", more.clone());
    assert!(same_folder(Path::new(&answer), &folder), "{answer}");

    let long = "a long line\n".repeat(2000);
    std::fs::write(folder.join("long.txt"), long).unwrap();
    let (_, about) = client.finish("hello", more);
    assert!(about.contains("long.txt | 2000 +++"), "{about}");
    assert!(!about.contains("a long line"), "{about}");

    assert_eq!(state(&repo), before);
    // Changed worktrees stay.
    drop(client.stdin.take());
    assert!(client.server.wait().unwrap().success());
    assert!(folder.join("new.txt").exists());
}

fn same_folder(one: &Path, other: &Path) -> bool {
    std::fs::canonicalize(one).unwrap() == std::fs::canonicalize(other).unwrap()
}

#[test]
fn an_unchanged_worktree_is_removed_until_the_session_goes_on() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let more = json!({
        "cwd": repo.join("sub"), "worktree": true, "options": { "mode": "read-only" },
    });
    let (folder, about) = client.finish("where", more);
    assert!(folder.ends_with("sub"), "{folder}");
    assert!(about.contains("\nworktree: removed"), "{about}");
    assert!(!Path::new(&folder).exists());
    assert_eq!(worktrees(&repo), [] as [PathBuf; 0]);

    // With what the caller has committed meanwhile, and the options of before.
    std::fs::write(repo.join("later.txt"), "").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "Later"]);
    let more = json!({ "cwd": folder, "session": "session-1" });
    let (answer, _) = client.finish("hello", more.clone());
    assert_eq!(answer, "hello (prompt 2, small, read-only)");
    let (_, about) = client.finish("edit", more.clone());
    let worktree = worktree_of(&about);
    assert!(worktree.join("later.txt").exists());
    assert!(about.contains("+++ b/sub/new.txt"), "{about}");
    assert_eq!(
        std::fs::read_to_string(repo.join("sub/a.txt")).unwrap(),
        "first\n"
    );

    // The caller took the changes over and has removed it.
    let path = worktree.to_str().unwrap();
    git(&repo, &["worktree", "remove", "--force", path]);
    let (answer, about) = client.finish("where", more.clone());
    assert_eq!(answer, folder);
    assert!(about.contains("\nworktree: removed"), "{about}");
    client.finish("edit", more.clone());
    std::fs::remove_dir_all(&worktree).unwrap();
    assert_eq!(client.finish("where", more).0, folder);
}

#[test]
fn a_worktree_needs_a_repository_and_a_new_session() {
    let mut client = Client::with_tasks();
    let empty = client.folder.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    git(&empty, &["init", "--quiet"]);
    let outside = client.failure("hello", json!({ "worktree": true }));
    assert!(outside.contains("not a git repository"), "{outside}");
    let error = client.failure("hello", json!({ "worktree": true, "cwd": empty }));
    assert!(error.contains("no commit yet"), "{error}");
    assert_eq!(client.overview()["agents"], json!([]));

    client.finish("hello", json!({}));
    let more = json!({ "worktree": true, "session": "session-1" });
    let error = client.failure("hello", more);
    assert!(error.contains("no worktree of its own"), "{error}");
}

#[test]
fn a_cancelled_prompt_leaves_a_worktree_only_with_changes() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let mut cancel = |prompt: &str, session: &str| {
        let task = client.start(prompt, json!({ "cwd": repo, "worktree": true }));
        client.overview_when(|overview| overview["prompts"][0]["session"] == session);
        let folder = worktrees(&repo).pop().unwrap();
        if prompt.starts_with("edit") {
            wait_until("a change", || folder.join("new.txt").exists());
        }
        let cancel = json!({ "agent": "fake", "session": session });
        client.call("cancel_prompt", cancel);
        let state = client.wait(&task);
        let (error, _) = texts(&state["result"]);
        assert!(error.contains("\nworktree: "), "{error}");
        folder
    };
    let unchanged = cancel("hang", "session-1");
    wait_until("it is removed", || !unchanged.exists());
    let changed = cancel("edit and hang", "session-2");

    let more = json!({ "cwd": repo, "session": "session-2" });
    let start = Instant::now();
    let about = loop {
        let (answer, about) = client.finish("hello", more.clone());
        if !answer.contains("busy") {
            break about;
        }
        assert!(start.elapsed() < PATIENCE, "{answer}");
    };
    assert!(same_folder(&worktree_of(&about), &changed));
    let more = json!({ "cwd": repo, "session": "session-1" });
    assert_eq!(
        client.finish("hello", more).0,
        "hello (prompt 2, small, edit)"
    );

    // When the client goes too.
    client.start("hang", json!({ "cwd": repo, "worktree": true }));
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-3");
    assert_eq!(worktrees(&repo).len(), 2);
    drop(client.stdin.take());
    assert!(client.server.wait().unwrap().success());
    assert_eq!(worktrees(&repo).len(), 1);
}

#[test]
fn an_agent_that_ends_in_a_worktree_can_go_on_there() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let more = json!({ "cwd": repo, "worktree": true });
    client.finish("edit", more);
    let more = json!({ "cwd": repo, "session": "session-1" });
    let error = client.failure("crash", more.clone());
    assert!(
        error.contains("\nworktree: ") && error.contains("+new"),
        "{error}"
    );
    let (answer, _) = client.finish("hello", more);
    assert_eq!(answer, "hello (prompt 3, small, edit)");
}

#[test]
fn an_agent_that_can_not_open_sessions_again_keeps_its_worktree() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let more = json!({ "agent": "forgets", "cwd": repo, "worktree": true });
    let (_, about) = client.finish("hello", more);
    assert!(about.contains("(nothing was changed"), "{about}");
    let folder = worktree_of(&about);
    assert!(folder.exists());
    let more = json!({ "agent": "forgets", "cwd": repo, "session": "session-1" });
    let (answer, _) = client.finish("hello", more);
    assert!(answer.starts_with("hello (prompt 2"), "{answer}");
    drop(client.stdin.take());
    assert!(client.server.wait().unwrap().success());
    assert!(!folder.exists());
}

/// A schema for `{"count": 1}`.
fn count() -> Value {
    let count = json!({ "count": { "type": "integer", "minimum": 1 } });
    json!({ "type": "object", "properties": count, "required": ["count"] })
}

#[test]
fn an_answer_comes_after_the_schema() {
    for agent in ["fake", "v1", "over-acp"] {
        let mut client = Client::with_tasks();
        let prompt = "answer\n{\"count\": \"two\"}\n{}\n{\"count\": 2}";
        let task = client.start(prompt, json!({ "agent": agent, "schema": count() }));
        let result = client.wait(&task)["result"].take();
        let fields = json!({ "answer": { "count": 2 }, "session": "session-1" });
        assert_eq!(result["structuredContent"], fields, "{agent}: {result}");
        let expected = ("{\"count\":2}".to_owned(), "session: session-1".to_owned());
        assert_eq!(texts(&result), expected);
    }
}

#[test]
fn what_does_not_match_is_told_to_the_agent() {
    let mut client = Client::with_tasks();
    let prompt = "answer\n{\"count\": \"two\"}\n{}";
    let error = client.failure(prompt, json!({ "schema": count() }));
    let (_, said) = error.split_once(" It said:\n").unwrap();
    assert!(
        error.contains("tried last did not match:\n- /: \"count\" is a"),
        "{error}"
    );
    let said: Vec<&str> = said.lines().collect();
    assert!(
        said[0].starts_with("error: The answer does not match"),
        "{said:?}"
    );
    assert_eq!(said[1], "- /count: \"two\" is not of type \"integer\"");
    // It was asked once more.
    assert!(
        said.last().unwrap().contains("(prompt 2, small, edit)"),
        "{said:?}"
    );
}

#[test]
fn an_agent_that_forgets_the_tool_is_reminded() {
    let mut client = Client::with_tasks();
    let more = json!({ "schema": count() });
    let (answer, _) = client.finish("answer later\n{\"count\": 3}", more.clone());
    assert_eq!(answer, "{\"count\":3}");
    let error = client.failure("hello", more.clone());
    assert!(
        error.starts_with("The agent handed in no answer") && error.contains("hello (prompt 1"),
        "{error}"
    );
    // Not one that has another problem.
    let error = client.failure("fail", more.clone());
    assert!(!error.contains("handed in"), "{error}");
    // What it was asked before has no answer to a later prompt.
    let more = json!({ "session": "session-1", "schema": count() });
    client.failure("hello", more);
}

#[test]
fn a_schema_need_not_be_for_an_object() {
    let mut client = Client::with_tasks();
    let schema = json!({
        "$defs": { "tree": { "type": "array", "items": { "$ref": "#/$defs/tree" } } },
        "oneOf": [{ "$ref": "#/$defs/tree" }, { "type": "null" }, { "items": { "$ref": "#" } }],
    });
    let more = json!({ "schema": schema });
    let (_, about) = client.finish("answer\n{\"answer\": [[], [[]]]}", {
        let mut more = more.clone();
        more["schema"]["oneOf"].as_array_mut().unwrap().pop();
        more
    });
    assert_eq!(about, "session: session-1");
    let error = client.failure("tool", more);
    let tool = error.lines().find(|line| line.starts_with('[')).unwrap();
    let tool: Value = serde_json::from_str(tool).unwrap();
    let input = &tool[0]["inputSchema"];
    assert_eq!(input["type"], "object");
    assert_eq!(input["$defs"], schema["$defs"]);
    let answers = &input["properties"]["answer"]["oneOf"];
    assert_eq!(answers[0]["$ref"], "#/$defs/tree");
    assert_eq!(answers[2]["items"]["$ref"], "#/properties/answer");

    let nothing = client.start("answer\n{\"answer\": null}", json!({ "schema": {} }));
    let result = client.wait(&nothing)["result"].take();
    let answer = result["structuredContent"]
        .as_object()
        .unwrap()
        .get("answer");
    assert_eq!(answer, Some(&Value::Null), "{result}");
}

#[test]
fn a_schema_that_is_not_valid_asks_nobody() {
    let mut client = Client::with_tasks();
    for schema in [
        json!({ "type": "objekt" }),
        json!({ "$ref": "#/$defs/missing" }),
        json!({ "$ref": "https://example.com/schema.json" }),
    ] {
        let error = client.failure("hello", json!({ "schema": schema }));
        assert!(error.contains("`schema` is not valid"), "{error}");
    }
    assert_eq!(client.overview()["agents"], json!([]));
}

#[test]
fn a_session_can_get_a_schema_later_and_another_one() {
    let mut client = Client::with_idle("0.3");
    let options = json!({ "mode": "read-only" });
    assert_eq!(
        client.finish("tool", json!({ "options": options })).0,
        "no tool"
    );
    let mut answer = |input: &str, schema: Value| {
        let more = json!({ "session": "session-1", "schema": schema });
        client.finish(&format!("answer\n{input}"), more).0
    };
    assert_eq!(answer("{\"count\": 1}", count()), "{\"count\":1}");
    assert_eq!(answer("{\"count\": 2}", count()), "{\"count\":2}");
    let text = json!({ "type": "string" });
    assert_eq!(answer("{\"answer\": \"x\"}", text.clone()), "\"x\"");

    // Without a schema, the tool is still there but nobody waits for it.
    let more = json!({ "session": "session-1" });
    let (said, _) = client.finish("answer\n{\"answer\": \"x\"}", more.clone());
    assert!(said.starts_with("error: Nobody waits"), "{said}");
    let (said, _) = client.finish("hello", more.clone());
    assert_eq!(said, "hello (prompt 6, small, read-only)");

    client.wait_for_end_of_agents();
    let more = json!({ "session": "session-1", "schema": text });
    let (said, _) = client.finish("answer\n{\"answer\": \"y\"}", more);
    assert_eq!(said, "\"y\"");
}

#[test]
fn an_agent_that_can_not_open_sessions_again_gets_a_schema_only_at_first() {
    let mut client = Client::with_tasks();
    client.finish("hello", json!({ "agent": "forgets" }));
    let more = json!({ "agent": "forgets", "session": "session-1", "schema": count() });
    let error = client.failure("hello", more);
    assert!(
        error.contains("only get a `schema` with the first prompt"),
        "{error}"
    );
}

#[test]
fn nobody_is_asked_whether_the_agent_may_answer() {
    let mut client = Client::with_tasks();
    let more = json!({ "schema": count() });
    let error = client.failure("ask to answer", more.clone());
    assert!(error.contains("permission: yes"), "{error}");

    // But for a command that is called like the tool, and when no answer is waited for.
    for (prompt, more) in [
        ("ask like it", more),
        ("ask to answer", json!({ "session": "session-1" })),
        ("ask to answer", json!({})),
    ] {
        let task = client.start(prompt, more);
        let state = client.wait(&task);
        assert_eq!(state["status"], "input_required", "{prompt}: {state}");
        client.request("tasks/cancel", json!({ "taskId": task }));
    }
}

#[test]
fn an_answer_after_a_schema_can_come_from_a_worktree() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let more = json!({ "cwd": repo, "worktree": true });
    client.finish("edit", more);
    let more = json!({ "cwd": repo, "session": "session-1", "schema": count() });
    let task = client.start("answer\n{\"count\": 1}", more);
    let result = client.wait(&task)["result"].take();
    let fields = &result["structuredContent"];
    assert_eq!(fields["answer"], json!({ "count": 1 }));
    let folder = fields["worktree"]["folder"].as_str().unwrap();
    assert!(Path::new(folder).join("new.txt").exists());
    assert_eq!(fields["worktree"]["commits"], json!([]));
    let diff = fields["worktree"]["diff"].as_str().unwrap();
    assert!(diff.contains("+changed"), "{diff}");
}

/// To ask the best `count` of the agents `fake`, `many` and `other`.
#[test]
fn an_answer_and_a_running_prompt_tell_what_was_used() {
    let mut client = Client::with_tasks();
    let (_, about) = client.finish("use", json!({}));
    let expected = "session: session-1\nused: context 1.5k of 10.0k (15 %), 2.7k tokens by this \
        prompt, session cost 0.3 USD";
    assert_eq!(about, expected);
    // What was used before is no more of the prompt.
    let session = json!({ "session": "session-1" });
    let (_, about) = client.finish("hello", session.clone());
    let expected = "session: session-1\nused: context 1.5k of 10.0k (15 %), session cost 0.3 USD";
    assert_eq!(about, expected);

    client.start("use and hang", session);
    let queued = json!({ "session": "session-1", "delivery": "queue" });
    client.start("hello", queued);
    let overview = client.overview_when(|overview| {
        overview["prompts"][0]["usage"]["tokens"] == 1200
            && overview["prompts"][1]["queued"] == true
    });
    let usage = json!({
        "context": 1200, "context_size": 10_000, "tokens": 1200, "session_cost": 0.3,
        "currency": "USD",
    });
    assert_eq!(overview["prompts"][0]["usage"], usage);
    assert_eq!(overview["prompts"][1].get("usage"), None, "{overview}");

    // Of one that tells nothing, nothing is said.
    client.start("hang", json!({}));
    let overview = client.overview_when(|overview| overview["prompts"][2]["session"].is_string());
    assert_eq!(overview["prompts"][2].get("usage"), None, "{overview}");
}

/// What content there is besides text: kind, type and first bytes.
fn media(result: &Value) -> Vec<(String, String, Vec<u8>)> {
    let content = result["content"].as_array().unwrap().iter();
    let media = content.filter(|block| block.get("data").is_some());
    let media = media.map(|block| {
        let text = |name: &str| block[name].as_str().unwrap().to_owned();
        let mut bytes = BASE64.decode(text("data")).unwrap();
        bytes.truncate(4);
        (text("type"), text("mimeType"), bytes)
    });
    media.collect()
}

/// The files that an answer names, with what is said of each.
fn media_files(about: &str) -> Vec<(PathBuf, String)> {
    let lines = about.lines().filter_map(|l| l.strip_prefix("media: "));
    let files = lines.map(|line| {
        let (file, what) = line.rsplit_once(" (").expect(line);
        (PathBuf::from(file), what.trim_end_matches(')').to_owned())
    });
    files.collect()
}

#[test]
fn pictures_and_sound_come_after_the_text_and_in_files() {
    let mut client = Client::with_tasks();
    let task = client.start(
        "media one png two wav svg junk png:3500001 three",
        json!({}),
    );
    let result = client.wait(&task)["result"].clone();
    let (text, about) = texts(&result);
    assert_eq!(text, "one two three");
    let png = || ("image".into(), "image/png".into(), b"\x89PNG".to_vec());
    let wav = ("audio".into(), "audio/wav".into(), b"RIFF".to_vec());
    assert_eq!(media(&result), [png(), wav]);
    let files = media_files(&about);
    let said: Vec<&str> = files.iter().map(|(_, said)| &**said).collect();
    let expected = [
        "image/png, 1 KB",
        "audio/wav, 1 KB",
        "image/svg+xml, 1 KB, only in the file",
        "application/octet-stream, 1 KB, only in the file",
        "image/png, 3.5 MB, only in the file",
    ];
    assert_eq!(said, expected, "{about}");
    let sizes = files.iter().map(|(file, _)| {
        let folder = file.parent().unwrap();
        assert!(folder.starts_with(client.folder.path()) && folder.ends_with("media"));
        std::fs::metadata(file).unwrap().len()
    });
    assert_eq!(sizes.collect::<Vec<_>>(), [8, 16, 6, 4, 3_500_001]);

    // Without a text there is none, and with a schema the data stays the answer.
    let task = client.start("media png", json!({}));
    let result = client.wait(&task)["result"].clone();
    assert!(texts(&result).0.starts_with("session: "), "{result}");
    assert_eq!(media(&result), [png()]);
    let task = client.start("media png\n{\"count\": 2}", json!({ "schema": count() }));
    let result = client.wait(&task)["result"].clone();
    let fields = &result["structuredContent"];
    assert_eq!(fields["answer"], json!({ "count": 2 }), "{result}");
    assert_eq!(fields["media"][0]["type"], "image/png", "{result}");
    assert_eq!(media(&result), [png()]);
}

#[test]
fn pictures_of_tools_are_only_named() {
    let mut client = Client::with_tasks();
    let task = client.start("shots 12", json!({}));
    let result = client.wait(&task)["result"].clone();
    // The one in the answer.
    assert_eq!(media(&result).len(), 1, "{result}");
    let about = result["content"][0]["text"].as_str().unwrap();
    let files = media_files(about);
    let sizes = files
        .iter()
        .map(|(file, _)| std::fs::metadata(file).unwrap().len());
    let expected = [112, 103, 104, 105, 106, 107, 108, 109, 110, 111];
    assert_eq!(sizes.collect::<Vec<_>>(), expected, "{about}");
    assert_eq!(files[0].1, "image/png, 1 KB");
    let said = "image/png, 1 KB, from the tool call: Shot ../../3";
    assert_eq!(files[1].1, said);
    let left_out = "media left out: 2 that tools have returned earlier";
    assert!(about.lines().any(|line| line == left_out), "{about}");
}

#[test]
fn all_media_of_several_answers_count_together() {
    let mut client = Client::with_tasks();
    let task = client.start("media a png:3000000 png:3000000 png", several(2, false));
    let result = client.wait(&task)["result"].take();
    let content = result["content"].as_array().unwrap().iter();
    let kinds: Vec<&str> = content.map(|it| it["type"].as_str().unwrap()).collect();
    // Of the second one only the last fits.
    let expected = ["text", "image", "image", "image", "text", "image", "text"];
    assert_eq!(kinds, expected);
    let second = result["content"][4]["text"].as_str().unwrap();
    assert!(second.starts_with("2. other "), "{second}");
    assert!(second.ends_with("\n\na"), "{second}");
    let files = media_files(second);
    let shown = files
        .iter()
        .map(|(_, said)| !said.ends_with("only in the file"));
    assert_eq!(shown.collect::<Vec<_>>(), [false, false, true], "{second}");
}

fn several(count: usize, same_vendor: bool) -> Value {
    let pick = json!({
        "best": "coding_agent", "agents": ["fake", "many", "other"], "count": count,
        "same_vendor": same_vendor,
    });
    json!({ "agent": null, "pick": pick })
}

/// Each text of a result.
fn blocks(result: &Value) -> Vec<&str> {
    let blocks = result["content"].as_array().unwrap().iter();
    blocks
        .map(|block| block["text"].as_str().unwrap())
        .collect()
}

#[test]
fn one_prompt_goes_to_several() {
    let mut client = Client::with_tasks();
    let task = client.start("hello", several(2, false));
    let result = client.wait(&task)["result"].take();
    let [first, second, about] = blocks(&result)[..] else {
        panic!("{result}");
    };
    let expected = "1. fake with the model large (coding_agent 60)\n\
        session: session-1\n\nhello (prompt 1, large, edit)";
    assert_eq!(first, expected);
    let expected = "2. other with the model medium (coding_agent 50)\n\
        session: session-1\n\nhello (prompt 1, medium, edit)";
    assert_eq!(second, expected);
    assert!(about.contains("Indexes: "), "{about}");
    let more = json!({ "agent": "other", "session": "session-1" });
    let (answer, _) = client.finish("again", more);
    assert_eq!(answer, "again (prompt 2, medium, edit)");

    let listed = client.call("agent_info", json!({ "pick": several(2, false)["pick"] }));
    let listed: Value = serde_json::from_str(&texts(&listed).0).unwrap();
    let models = listed["models"].as_array().unwrap().iter();
    let models: Vec<&Value> = models.map(|model| &model["model"]).collect();
    assert_eq!(models, ["large", "medium"], "{listed}");
}

#[test]
fn several_can_be_of_one_maker_and_fewer_than_wanted() {
    let mut client = Client::with_tasks();
    let task = client.start("pid", several(3, false));
    let result = client.wait(&task)["result"].take();
    let texts = blocks(&result);
    assert_eq!(texts.len(), 3, "{result}");
    assert!(texts[2].starts_with("2 instead of 3: "), "{result}");

    let task = client.start("pid", several(3, true));
    let result = client.wait(&task)["result"].take();
    let texts = blocks(&result);
    assert_eq!(texts.len(), 4, "{result}");
    assert!(texts[2].starts_with("3. other with the model tiny"));
    // Two models of an agent share its process.
    let pid = |text: &str| text.lines().last().unwrap().to_owned();
    assert_eq!(pid(texts[1]), pid(texts[2]));
    assert_ne!(pid(texts[0]), pid(texts[1]));
}

#[test]
fn one_that_fails_does_not_hide_the_others() {
    let mut client = Client::with_tasks();
    let task = client.start("other fails", several(2, false));
    let result = client.wait(&task)["result"].take();
    assert_ne!(result["isError"], true, "{result}");
    let texts = blocks(&result);
    assert!(texts[0].ends_with("\n\ndone"), "{result}");
    let (head, error) = texts[1].split_once('\n').unwrap();
    assert!(head.starts_with("2. other with") && head.ends_with(" failed"));
    assert!(error.contains("out of quota"), "{error}");

    // Also if it does not come to a prompt.
    let mut more = several(2, false);
    more["options"] = json!({ "mode": "none" });
    let error = client.failure("hello", more);
    assert!(
        error.starts_with("1. fake with") && error.contains("read-only"),
        "{error}"
    );
    let error = client.failure("fail", several(2, false));
    assert!(error.contains("out of quota"), "{error}");
}

#[test]
fn several_ask_the_user_at_once() {
    let mut client = Client::with_tasks();
    let task = client.start("permission", several(3, true));
    client.overview_when(|overview| {
        let prompts = overview["prompts"].as_array().unwrap();
        prompts.len() == 3 && prompts.iter().all(|p| p["waits_for_answer"] == true)
    });
    // An agent waits a moment before the client is asked.
    let start = Instant::now();
    let state = loop {
        let state = client.wait(&task);
        if state["inputRequests"].as_object().unwrap().len() == 3 {
            break state;
        }
        assert!(start.elapsed() < PATIENCE, "{state}");
        std::thread::sleep(Duration::from_millis(20));
    };
    // Only one gets a yes.
    let questions = state["inputRequests"].as_object().unwrap();
    let answers = questions.iter().map(|(key, question)| {
        let message = question["params"]["message"].as_str().unwrap();
        let is_tiny = message.starts_with("The other (tiny) asks for permission: Run command?");
        let decision = if is_tiny { "yes" } else { "no" };
        let answer = json!({ "action": "accept", "content": { "decision": decision } });
        (key.clone(), answer)
    });
    let answers: Value = answers.collect::<serde_json::Map<_, _>>().into();
    client.request(
        "tasks/update",
        json!({ "taskId": task, "inputResponses": answers }),
    );
    let result = client.wait(&task)["result"].take();
    let texts = blocks(&result);
    for (text, decision) in texts.iter().zip(["no", "no", "yes"]) {
        assert!(text.ends_with(&format!("permission: {decision}")), "{text}");
    }
}

#[test]
fn several_can_be_cancelled_one_by_one_or_together() {
    let mut client = Client::with_tasks();
    let is_running = |count: usize| {
        move |overview: &Value| {
            let prompts = overview["prompts"].as_array().unwrap();
            prompts.len() == count && prompts.iter().all(|p| p["session"].is_string())
        }
    };
    let task = client.start("hang", several(3, true));
    client.overview_when(is_running(3));
    let mut cancel = |agent: &str, session: &str| {
        let cancel = json!({ "agent": agent, "session": session });
        let (said, _) = texts(&client.call("cancel_prompt", cancel));
        assert!(said.starts_with("Cancelled"), "{said}");
    };
    cancel("other", "session-1");
    cancel("fake", "session-1");
    let left = client.overview_when(is_running(1));
    assert_eq!(left["prompts"][0]["session"], "session-2");
    let state = client.request("tasks/get", json!({ "taskId": task }));
    assert_eq!(state["status"], "working");

    client.request("tasks/cancel", json!({ "taskId": task }));
    client.overview_when(is_running(0));
    // The agent has stopped too, not only we have stopped waiting for it.
    let start = Instant::now();
    loop {
        let more = json!({ "agent": "other", "session": "session-2" });
        let (answer, _) = client.finish("hello", more);
        if !answer.contains("busy") {
            assert!(answer.starts_with("hello (prompt "), "{answer}");
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{answer}");
    }
}

#[test]
fn several_answer_after_a_schema_each_in_a_worktree() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let mut more = several(3, true);
    more["cwd"] = json!(repo);
    more["worktree"] = json!(true);
    let task = client.start("edit", more.clone());
    let result = client.wait(&task)["result"].take();
    let folders: Vec<PathBuf> = blocks(&result)[..3]
        .iter()
        .map(|text| worktree_of(text))
        .collect();
    assert_eq!(worktrees(&repo).len(), 3);
    for folder in &folders {
        // Each has changed only its own.
        let changed = std::fs::read_to_string(folder.join("a.txt")).unwrap();
        assert_eq!(changed, "first\nchanged\n");
    }

    more["schema"] = count();
    more["pick"]["all_values"] = json!(true);
    let task = client.start("answer\n{\"count\": 2}", more);
    let result = client.wait(&task)["result"].take();
    assert_eq!(
        blocks(&result)[0].lines().next(),
        Some("1. fake with the model large (coding_agent 60)")
    );
    let answers = result["structuredContent"]["answers"].as_array().unwrap();
    assert_eq!(answers.len(), 3, "{result}");
    for (answer, model) in answers.iter().zip(["large", "medium", "tiny"]) {
        assert_eq!(answer["answer"], json!({ "count": 2 }), "{answer}");
        assert_eq!(answer["model"], model);
        assert_eq!(answer["worktree"]["removed"], true, "{answer}");
    }
    assert_eq!(answers[2]["agent"], "other");
    assert_eq!(answers[0]["values"]["price"], 9.25);
    assert_eq!(answers[2]["values"], json!({ "coding_agent": 40 }));
    assert_eq!(worktrees(&repo).len(), 3);
}

/// The answer once the session is free again.
fn finish_when_free(client: &mut Client, prompt: &str, more: &Value) -> (String, String) {
    let start = Instant::now();
    loop {
        let answer = client.finish(prompt, more.clone());
        if !answer.0.contains("busy") {
            return answer;
        }
        assert!(start.elapsed() < PATIENCE, "{answer:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_folder_of_a_follow_up_can_be_gone_with_its_worktree_and_agent() {
    for (agent, session) in [("fake", "session-1"), ("early", "session-2")] {
        let mut client = Client::with_idle("1");
        let repo = repository(&client.folder);
        let more = json!({ "agent": agent, "cwd": repo, "worktree": true });
        let (folder, _) = client.finish("where", more);
        assert!(!Path::new(&folder).exists());
        client.wait_for_end_of_agents();
        let more = json!({ "agent": agent, "cwd": folder, "session": session });
        assert_eq!(client.finish("where", more).0, folder, "{agent}");
    }
}

/// Waits until the agent `slow` is at `method`, and cancels.
fn cancel_at(client: &mut Client, task: &str, method: &str) {
    let slow = client.folder.path().join("slow");
    wait_until(method, || {
        std::fs::read_to_string(&slow).is_ok_and(|at| at == method)
    });
    client.request("tasks/cancel", json!({ "taskId": task }));
    std::fs::remove_file(slow).unwrap();
}

#[test]
fn a_prompt_cancelled_before_the_agent_has_it_leaves_no_worktree() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let more = json!({
        "agent": "slow", "cwd": repo, "worktree": true, "options": { "mode": "read-only" },
    });
    let task = client.start("hello", more);
    cancel_at(&mut client, &task, "session/set_config_option");
    wait_until("it is removed", || worktrees(&repo).is_empty());
}

#[test]
fn a_session_can_get_a_schema_after_its_opening_was_cancelled() {
    let mut client = Client::with_tasks();
    let more = json!({ "agent": "slow", "session": "stored" });
    let task = client.start("hello", more.clone());
    cancel_at(&mut client, &task, "session/resume");
    let mut more = more;
    more["schema"] = count();
    let start = Instant::now();
    let answer = loop {
        let task = client.start("answer\n{\"count\": 1}", more.clone());
        let (answer, _) = texts(&client.wait(&task)["result"]);
        if !answer.contains("busy") {
            break answer;
        }
        assert!(start.elapsed() < PATIENCE, "{answer}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(answer, "{\"count\":1}");
}

/// Git runs the hook with a shell, also on Windows, but it has to be executable elsewhere.
#[cfg(unix)]
#[test]
fn a_follow_up_cancelled_while_its_worktree_is_made_leaves_none() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    client.finish("hello", json!({ "cwd": repo, "worktree": true }));
    std::fs::write(repo.join("later.txt"), "").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "Later"]);
    let hook = repo.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nsleep 0.5\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let more = json!({ "cwd": repo, "session": "session-1" });
    let task = client.start("hello", more.clone());
    wait_until("it is made", || !worktrees(&repo).is_empty());
    client.request("tasks/cancel", json!({ "taskId": task }));
    wait_until("it is removed", || worktrees(&repo).is_empty());
    let (_, about) = finish_when_free(&mut client, "edit", &more);
    assert!(about.contains("+++ b/new.txt"), "{about}");
    assert!(!about.contains("later.txt"), "{about}");
}

#[test]
fn a_follow_up_that_is_refused_leaves_the_session_open() {
    let mut client = Client::with_tasks();
    let more = json!({ "schema": count() });
    client.finish("answer\n{\"count\": 1}", more);
    let more = json!({ "session": "session-1", "schema": { "type": "string" }, "meta": {} });
    let error = client.failure("hello", more);
    assert!(error.contains("`meta` only counts"), "{error}");
    // Opened again, it would not have the tool.
    let (said, _) = client.finish("tool", json!({ "session": "session-1" }));
    assert!(said.contains("\"answer\""), "{said}");
}

const ASKS: &str = r#".message.method == "session/request_permission""#;

impl Client {
    /// The result of a tool that answers in JSON.
    fn json(&mut self, tool: &str, arguments: Value) -> Value {
        let result = self.call(tool, arguments);
        let (text, _) = texts(&result);
        serde_json::from_str(&text).expect(&text)
    }

    fn set_hook(&mut self, hook: Value) -> String {
        texts(&self.call("set_hook", json!({ "hook": hook }))).0
    }
}

#[test]
fn a_hook_answers_for_the_user() {
    let shared = Shared::start(&folder());
    let (mut one, mut two) = (shared.client("one"), shared.client("two"));
    // The agents run already: it counts from the next message on.
    for agent in ["fake", "v1"] {
        one.finish("hello", json!({ "agent": agent }));
    }
    let hook = json!({ "id": "no", "when": ASKS, "run": "exit 2", "wait": true });
    assert_eq!(two.set_hook(hook.clone()), "Added the hook `no`.");
    for agent in ["fake", "v1"] {
        let (answer, _) = one.finish("permission", json!({ "agent": agent }));
        assert_eq!(answer, "permission: no", "{agent}");
    }

    let mut hooks = two.json("hooks", json!({}));
    let file = shared.folder.path().join("hooks.json");
    assert_eq!(hooks["file"], json!(file));
    assert_eq!(hooks["hooks"][0]["hook"], hook);
    let runs = hooks["hooks"][0]["last_runs"].take();
    let runs = runs.as_array().unwrap();
    assert_eq!(runs.len(), 2);
    for (run, agent) in runs.iter().zip(["fake", "v1"]) {
        assert_eq!(
            (&run["agent"], &run["outcome"]),
            (&json!(agent), &json!("denied it"))
        );
        assert_eq!(run["session"], "session-2");
    }

    let removed = texts(&two.call("set_hook", json!({ "remove": "no" }))).0;
    assert_eq!(removed, "Removed the hook `no`.");
    let removed = texts(&two.call("set_hook", json!({ "remove": "no" }))).0;
    assert!(removed.contains("There is no hook `no`"), "{removed}");
    let task = one.start("permission", json!({}));
    assert_eq!(one.wait(&task)["status"], "input_required");
}

#[test]
fn a_hook_changes_prompts_and_sees_the_end_of_a_turn() {
    let mut client = Client::with_tasks();
    let when = r#".message.method == "session/prompt""#;
    let set = r#".message | .params.prompt[0].text += " there""#;
    client.set_hook(json!({ "id": "polite", "when": when, "set": set }));
    client.set_hook(json!({ "id": "done", "when": ".text", "run": "echo done > done.txt" }));
    let (answer, _) = client.finish("hello", json!({}));
    assert_eq!(answer, "hello there (prompt 1, small, edit)");
    let done = client.folder.path().join("done.txt");
    wait_until("the end was not seen", || done.exists());
}

#[test]
fn filters_can_be_tried() {
    let mut client = Client::with_tasks();
    let none = client.call("try_hook", json!({ "when": ".", "agent": "fake" }));
    assert_eq!(texts(&none).0, r#"{"messages":0,"fires_for":0}"#);
    for prompt in ["one", "two"] {
        client.finish(prompt, json!({}));
    }
    let mut tried = |arguments: Value| client.json("try_hook", arguments);
    let ends = tried(json!({ "when": ".text", "agent": "The fake" }));
    assert_eq!(ends["fires_for"], 2, "{ends}");
    let ends = tried(json!({ "when": ".text", "agent": "fake", "session": "session-2" }));
    assert_eq!(
        ends["last"],
        json!([{ "match": "two (prompt 1, small, edit)" }])
    );
    let prompts = json!({
        "when": r#"select(.message.method == "session/prompt") | .message.params.prompt[0].text"#,
        "set": ".message | {method, was: (.params.prompt | length)}", "agent": "fake", "limit": 1,
    });
    let prompts = tried(prompts);
    assert_eq!(prompts["fires_for"], 2, "{prompts}");
    let message = json!({ "method": "session/prompt", "was": 1 });
    assert_eq!(
        prompts["last"],
        json!([{ "match": "two", "message": message }])
    );
    let fails = tried(json!({ "when": ".message.jsonrpc | keys", "agent": "fake" }));
    assert_eq!(fails["fails_for"], fails["messages"]);

    let input = json!({ "message": { "method": "x" } });
    let mut one = |when: &str| tried(json!({ "when": when, "input": input }));
    assert_eq!(one(".tool.kind"), "does_not_fire");
    assert_eq!(one(".message.method"), json!({ "fires": { "match": "x" } }));
    assert!(one(".message.method.y")["error"].is_string());
}

#[test]
fn a_wrong_hook_is_not_saved_and_one_in_the_file_is_told() {
    let mut client = Client::with_tasks();
    let file = client.folder.path().join("hooks.json");
    for (hook, error) in [
        (
            json!({ "id": "a", "when": "lenght", "run": "x" }),
            "there is no filter lenght/0",
        ),
        (json!({ "id": "a", "when": "." }), "it needs a command"),
    ] {
        let text = client.set_hook(hook);
        assert!(text.contains(error), "{text}");
    }
    assert!(!file.exists());
    std::fs::write(&file, r#"[{"id": "typo", "wen": ".", "run": "x"}]"#).unwrap();
    let hooks = client.json("hooks", json!({}));
    let error = hooks["hooks"][0]["not_used"].as_str().unwrap();
    assert!(error.contains("unknown field `wen`"), "{error}");
    std::fs::write(&file, "[{").unwrap();
    for (tool, arguments) in [
        ("hooks", json!({})),
        (
            "set_hook",
            json!({ "hook": { "id": "a", "when": ".", "run": "x" } }),
        ),
    ] {
        let result = client.call(tool, arguments);
        assert_eq!(result["isError"], true, "{result}");
    }
    assert_eq!(
        client.finish("hello", json!({})).0,
        "hello (prompt 1, small, edit)"
    );
}

fn lines(path: &Path, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(path, text).unwrap();
}

/// A session of Claude Code in `cwd`: a prompt, a command and an answer.
fn claude_session(path: &Path, day: u32, cwd: &Path, prompt: &str) {
    let line = |second: u32, parent: Option<&str>, message: Value| {
        json!({
            "type": message["role"], "uuid": format!("m{second}"), "parentUuid": parent,
            "timestamp": format!("2026-12-{day:02}T10:00:{second:02}.000Z"), "cwd": cwd,
            "message": message,
        })
    };
    let answer = |id: &str, content: Value| {
        json!({
            "role": "assistant", "id": id, "type": "message", "model": "claude-opus-5-6",
            "content": content, "usage": { "input_tokens": 10, "output_tokens": 200 },
        })
    };
    let call = json!([{
        "type": "tool_use", "id": "t", "name": "Bash", "input": { "command": "docker ps" },
    }]);
    let result = json!([{ "type": "tool_result", "tool_use_id": "t", "content": "none" }]);
    let done = json!([{ "type": "text", "text": "All done" }]);
    lines(
        path,
        &[
            line(0, None, json!({ "role": "user", "content": prompt })),
            line(1, Some("m0"), answer("a1", call)),
            line(2, Some("m1"), json!({ "role": "user", "content": result })),
            line(3, Some("m2"), answer("a2", done)),
        ],
    );
}

const ROLLOUT: &str = "01a00000-0000-7000-8000-000000000001";
const ARCHIVED: &str = "01a00000-0000-7000-8000-000000000002";

fn codex_session(folder: &Path, id: &str, day: u32, cwd: &Path) {
    let name = format!("rollout-2026-12-{day:02}T10-00-00-{id}.jsonl");
    let prompt = json!([{ "type": "input_text", "text": "Look at the code" }]);
    let line = |kind: &str, payload: Value| {
        json!({
            "timestamp": format!("2026-12-{day:02}T10:00:00.000Z"), "type": kind,
            "payload": payload,
        })
    };
    lines(
        &folder.join(name),
        &[
            line("session_meta", json!({ "id": id, "cwd": cwd })),
            line(
                "response_item",
                json!({ "type": "message", "role": "user", "content": prompt }),
            ),
        ],
    );
}

/// Sessions of Claude Code (days 1 to 3, the last one in a folder that is gone, the first with a
/// subagent) and Codex (4, and 5 archived), and the fake agent as both of them.
fn client_with_past() -> Client {
    let folder = folder();
    let command = example("fake_agent");
    let agent = |id: &str, arg: &str| {
        let source = json!({ "type": "custom", "command": command, "args": [arg] });
        json!({ "id": id, "name": id, "source": source })
    };
    let agents = [
        agent("my claude", "claude-agent-acp"),
        agent("x", "codex-acp"),
    ];
    let agents = json!({ "agents": agents }).to_string();
    std::fs::write(folder.path().join("agents.json"), agents).unwrap();
    let at = |path: &str| folder.path().join(path);
    let (work, gone) = (at("work"), at("gone"));
    std::fs::create_dir_all(&work).unwrap();
    let sessions = "claude/projects/work";
    let session = |id: &str| at(&format!("{sessions}/{id}.jsonl"));
    claude_session(&session("stored"), 1, &work, "Fix the login");
    let subagent = at(&format!("{sessions}/stored/subagents/agent-1.jsonl"));
    claude_session(&subagent, 1, &work, "Search the needle");
    claude_session(&session("second"), 2, &work, "Write a test");
    claude_session(&session("third"), 3, &gone, "Fix the logout");
    codex_session(&at("codex/sessions/2026/12/04"), ROLLOUT, 4, &work);
    codex_session(&at("codex/archived_sessions"), ARCHIVED, 5, &work);
    Client::start_in(&folder, can_all(), &[])
}

fn ids(found: &Value) -> Vec<&str> {
    let sessions = found["sessions"].as_array().expect("sessions").iter();
    sessions.map(|it| it["id"].as_str().unwrap()).collect()
}

#[test]
fn past_sessions_are_listed_and_go_on() {
    let mut client = client_with_past();
    let work = client.folder.path().join("work");
    let mut past = |arguments: Value| client.json("past_sessions", arguments);
    let all = past(json!({}));
    assert_eq!(ids(&all), [ARCHIVED, ROLLOUT, "third", "second", "stored"]);
    assert!(all.get("next_offset").is_none(), "{all}");
    let can_go_on = all["sessions"].as_array().unwrap().iter();
    let can_go_on: Vec<_> = can_go_on
        .map(|it| it["ask_agent"]["agent"].as_str())
        .collect();
    let claude = Some("my claude");
    assert_eq!(can_go_on, [None, Some("x"), claude, claude, claude]);
    // Its folder is gone
    assert_eq!(all["sessions"][2]["ask_agent"].get("cwd"), None);

    let found = past(json!({ "text": "LOGIN", "folder": work, "since": "2026-12-01" }));
    let session = &found["sessions"][0];
    assert_eq!(session["matches"][0]["excerpt"], "Fix the login");
    let mut go_on = json!({ "agent": "my claude", "session": "stored", "cwd": work });
    let usage = json!({ "input": 20, "output": 400, "cache_read": 0, "cache_write": 0 });
    for (field, value) in [
        ("agent", json!("claude")),
        ("title", json!("Fix the login")),
        ("cwd", json!(work)),
        ("updated_at", json!("2026-12-01T10:00:03Z")),
        ("message_count", json!(4)),
        ("usage", usage),
        ("ask_agent", go_on.clone()),
    ] {
        assert_eq!(session[field], value, "{field}");
    }
    assert_eq!(ids(&found).len(), 1);

    let mut pages = Vec::new();
    let mut offset = json!(0);
    while !offset.is_null() {
        let page = past(json!({ "limit": 2, "offset": offset }));
        pages.push(ids(&page).len());
        offset = page["next_offset"].clone();
    }
    assert_eq!(pages, [2, 2, 1]);
    let mut past = |arguments: Value| ids(&past(arguments)).join(" ");
    assert_eq!(past(json!({ "until": "2026-12-01" })), "stored");
    assert_eq!(past(json!({ "agents": ["codex"], "limit": 1 })), ARCHIVED);
    assert_eq!(past(json!({ "text": "docker" })), "");
    let tools = json!({ "text": "docker", "tools": true, "limit": 1 });
    assert_eq!(past(tools), "third");
    let needle = json!({ "text": "needle", "subagents": true });
    assert_eq!(past(needle), "agent-1");
    assert_eq!(past(json!({ "id": "agent-1" })), "agent-1");

    go_on["prompt"] = json!("hello");
    let task = client.call("ask_agent", go_on)["taskId"].clone();
    let state = client.wait(task.as_str().unwrap());
    let answer = texts(&state["result"]).0;
    assert_eq!(answer, "hello (prompt 1, small, edit)", "{state}");
}

/// An update takes the file of the program away from those that run.
#[cfg(target_os = "linux")]
#[test]
fn past_sessions_are_there_after_an_update() {
    // A link, and beside it: the same file system, and no copy that somebody has open for writing.
    let program = Path::new(env!("CARGO_BIN_EXE_agentpool-mcp"));
    let own = program.with_file_name(format!("agentpool-mcp-updated-{}", std::process::id()));
    std::fs::hard_link(program, &own).unwrap();
    let folder = folder();
    let mut client = Client::of(server_at(&own, &folder), &folder, can_all());
    client.call("running_prompts", json!({}));
    std::fs::remove_file(&own).unwrap();
    let past = client.json("past_sessions", json!({}));
    assert_eq!(past["sessions"], json!([]), "{past}");
}

#[test]
fn past_sessions_go_through_a_jq_filter() {
    let mut client = client_with_past();
    let mut past = |arguments: Value| client.json("past_sessions", arguments);
    let commands = "def calls: .messages[].parts[] | select(.type == \"tool_call\");\n\
                    calls | select(.name == \"Bash\") | .args.command # of a shell";
    let found = past(json!({ "jq": commands, "limit": 4 }));
    // Codex has run none, and is looked at all the same
    assert_eq!(ids(&found), ["third", "second"]);
    assert_eq!(found["sessions"][1]["outputs"], json!(["docker ps"]));
    assert_eq!(found["sessions"][1]["ask_agent"]["session"], "second");
    assert_eq!(
        (&found["stopped"], &found["next_offset"]),
        (&json!("limit"), &json!(4))
    );
    let rest = past(json!({ "jq": commands, "offset": 4 }));
    assert_eq!(ids(&rest), ["stored"]);
    assert!(rest.get("stopped").is_none(), "{rest}");

    let fails = past(json!({ "jq": ".messages[-1].text, error(\"no\")", "agents": ["claude"] }));
    assert_eq!(fails["sessions"][0]["outputs"], json!(["All done"]));
    assert_eq!(fails["errors"][2]["place"], "stored", "{fails}");
    assert_eq!(fails["errors"][2]["message"], "no");

    // 15 KB each: two fit, and each comes whole
    let long = "range(3) | \"\" + (\"x\" * 5000)";
    let mut offset = json!(0);
    let mut seen = Vec::new();
    while !offset.is_null() {
        let page = past(json!({ "jq": long, "offset": offset }));
        for session in page["sessions"].as_array().unwrap() {
            assert_eq!(session["outputs"].as_array().unwrap().len(), 3);
            assert!(session.get("cut").is_none());
        }
        seen.push(ids(&page).len());
        offset = page["next_offset"].clone();
        assert_eq!(page["stopped"] == "size", !offset.is_null());
    }
    assert_eq!(seen, [2, 2, 1]);
    // More than fits, by itself
    let huge = json!({ "jq": "range(100) | \"\" + (\"x\" * 5000)", "id": "stored" });
    let huge = past(huge);
    assert_eq!(
        (&huge["stopped"], &huge["next_offset"]),
        (&json!("size"), &json!(1))
    );
    assert!(huge["sessions"][0]["outputs"].as_array().unwrap().len() > 5);
    assert_eq!(huge["sessions"][0]["cut"], true);
    // One output that is too long by itself
    let one = past(json!({ "jq": "\"\" + (\"x\" * 50000)", "id": "stored" }));
    assert_eq!(one["errors"][0]["place"], "stored", "{one}");

    for (arguments, error) in [
        (
            json!({ "jq": ".messages | lenght" }),
            "lenght/0 (line 1, column 13)",
        ),
        (json!({ "jq": ".), (." }), "`jq`: "),
        (
            json!({ "since": "yesterday" }),
            "`since`: `yesterday` is not like",
        ),
        (json!({ "folder": "work" }), "absolute"),
        (json!({ "tools": true }), "there is none"),
        (
            json!({ "usage": "day", "jq": "." }),
            "`usage` is of all sessions",
        ),
    ] {
        let result = client.call("past_sessions", arguments);
        assert_eq!(result["isError"], true, "{result}");
        let text = texts(&result).0;
        assert!(text.contains(error), "{text}");
    }
}

#[test]
fn the_tokens_of_past_sessions_are_summed_up() {
    let mut client = client_with_past();
    let mut usage = |arguments: Value| client.json("past_sessions", arguments);
    let row = |time: &str, responses: u32| {
        json!({
            "time": time, "agent": "claude", "model": "claude-opus-5-6", "responses": responses,
            "input": responses * 10, "output": responses * 200, "cache_read": 0, "cache_write": 0,
        })
    };
    // The first day has a subagent
    let days = usage(json!({ "usage": "day", "since": "2026-12-01", "until": "2026-12-02" }));
    assert_eq!(
        days["usage"],
        json!([row("2026-12-02", 2), row("2026-12-01", 4)])
    );
    let hours = json!({ "usage": "hour", "since": "2026-12-01", "limit": 1 });
    let hours = usage(hours);
    assert_eq!(hours["usage"], json!([row("2026-12-03T10", 2)]));
    assert_eq!(hours["next_offset"], 1);
    let total = json!({ "usage": "total", "since": "2026-12-01", "agents": ["claude"] });
    let total = usage(total);
    assert_eq!(total["usage"][0]["output"], 1600);
    assert_eq!(total["usage"][0].get("time"), None);
    assert_eq!(total["since"], "2026-12-01T00:00:00Z");
}

#[test]
fn a_long_look_at_past_sessions_ends_when_nobody_waits() {
    let mut client = client_with_past();
    let start = Instant::now();
    let forever = json!({
        "jsonrpc": "2.0", "id": 99, "method": "tools/call",
        "params": {
            "name": "past_sessions", "arguments": { "jq": "last(range(1e15))" },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    });
    writeln!(client.stdin.as_mut().unwrap(), "{forever}").unwrap();
    client.json("hooks", json!({}));
    std::thread::sleep(Duration::from_millis(300));
    drop(client.stdin.take());
    assert!(client.server.wait().unwrap().success());
    // It would take 30 seconds
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "{:?}",
        start.elapsed()
    );
}
