//! Others look at the sessions of a shared server and take part in them, as the app does: over ACP, with
//! JSON as it is on the wire.

use std::collections::VecDeque;
use std::sync::mpsc::RecvTimeoutError;

use agentpool_core::shared_server::{SharedSession, SharedState, Wants};

use super::*;

struct Viewer {
    stream: TcpStream,
    messages: Receiver<Value>,
    /// Came while something else was waited for.
    early: VecDeque<Value>,
    requests: u64,
    /// All that was shown of the session it looks at.
    shown: Vec<Value>,
}

fn app(shared: &Shared) -> SharedServer {
    serde_json::from_value(file_of_server(&shared.folder).1).unwrap()
}

/// The sessions once they are as wanted.
fn sessions_when(
    shared: &Shared,
    wanted: impl Fn(&[SharedSession]) -> bool + Send + 'static,
) -> Vec<SharedSession> {
    let app = app(shared);
    let (tx, seen) = channel();
    std::thread::spawn(move || {
        let _ = app.follow_sessions(|sessions| {
            let is_it = wanted(&sessions);
            let _ = tx.send((is_it, sessions));
            !is_it
        });
    });
    let mut last = Vec::new();
    loop {
        match seen.recv_timeout(PATIENCE) {
            Ok((true, sessions)) => return sessions,
            Ok((false, sessions)) => last = sessions,
            Err(_) => panic!("{last:?}"),
        }
    }
}

fn is(state: SharedState) -> impl Fn(&[SharedSession]) -> bool {
    move |sessions| {
        sessions
            .first()
            .is_some_and(|session| session.state == state)
    }
}

impl Viewer {
    /// Look at a session of the fake agent.
    fn new(shared: &Shared, session: &str) -> Self {
        Self::of(shared, "fake", session)
    }

    fn of(shared: &Shared, agent: &str, session: &str) -> Self {
        let mut viewer = Self::unread(shared, agent);
        let params = json!({
            "sessionId": session, "cwd": "/", "replayFrom": { "type": "start" },
        });
        let answer = viewer.ask("session/resume", params);
        assert!(answer["result"]["configOptions"].is_array(), "{answer}");
        viewer
    }

    fn unread(shared: &Shared, agent: &str) -> Self {
        let stream = app(shared).connect_for(Wants::Agent(agent.into())).unwrap();
        let lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let (tx, messages) = channel();
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        let mut viewer = Self {
            stream,
            messages,
            early: VecDeque::new(),
            requests: 0,
            shown: Vec::new(),
        };
        let about = viewer.ask(
            "initialize",
            json!({
                "protocolVersion": 2, "info": { "name": "the app", "version": "1" },
                "capabilities": { "elicitation": { "form": {}, "url": {} } },
            }),
        );
        assert_eq!(about["result"]["info"]["name"], "fake");
        viewer
    }

    fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        writeln!(self.stream, "{message}").unwrap();
    }

    fn next(&mut self) -> Value {
        let message = self.messages.recv_timeout(PATIENCE).expect("a message");
        if message["method"] == "session/update" {
            self.shown.push(message["params"]["update"].clone());
        }
        message
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.requests += 1;
        let id = self.requests;
        self.send(json!({ "id": id, "method": method, "params": params }));
        loop {
            let message = self.next();
            if message["id"] == id && message["method"].is_null() {
                return message;
            }
            if message["method"] != "session/update" {
                self.early.push_back(message);
            }
        }
    }

    /// Without waiting for the answer. Returns its ID.
    fn send_prompt(&mut self, session: &str, text: &str) -> u64 {
        self.requests += 1;
        let params = json!({ "sessionId": session, "prompt": [{ "type": "text", "text": text }] });
        self.send(json!({ "id": self.requests, "method": "session/prompt", "params": params }));
        self.requests
    }

    fn prompt(&mut self, session: &str, text: &str) -> Value {
        let prompt = json!([{ "type": "text", "text": text }]);
        self.ask(
            "session/prompt",
            json!({ "sessionId": session, "prompt": prompt }),
        )
    }

    /// The next message with this method.
    fn wait_for(&mut self, method: &str) -> Value {
        if let Some(at) = self.early.iter().position(|it| it["method"] == method) {
            return self.early.remove(at).unwrap();
        }
        loop {
            let message = self.next();
            if message["method"] == method {
                return message;
            }
        }
    }

    /// What was said until `text` was.
    fn read_until(&mut self, text: &str) -> String {
        loop {
            let said = self.transcript();
            if said.contains(text) {
                return said;
            }
            self.next();
        }
    }

    /// Prompts and answers, each message once.
    fn transcript(&self) -> String {
        let mut messages: Vec<(&str, String)> = Vec::new();
        for update in &self.shown {
            let Some(id) = update["messageId"].as_str() else {
                continue;
            };
            let content = &update["content"];
            let blocks = content
                .as_array()
                .map_or(std::slice::from_ref(content), Vec::as_slice);
            let text: String = blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect();
            let is_chunk = update["sessionUpdate"]
                .as_str()
                .unwrap()
                .ends_with("_chunk");
            match messages.iter_mut().find(|(known, _)| *known == id) {
                Some((_, all)) if is_chunk => all.push_str(&text),
                Some((_, all)) => *all = text,
                None => messages.push((id, text)),
            }
        }
        let lines: Vec<String> = messages.into_iter().map(|(_, text)| text).collect();
        lines.join("\n")
    }

    fn answer(&mut self, question: &Value, option: &str) {
        let chosen = json!({ "outcome": { "outcome": "selected", "optionId": option } });
        self.send(json!({ "id": question["id"], "result": chosen }));
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // Its reader has the connection too.
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[test]
fn two_look_at_a_turn_and_steer_it() {
    let shared = Shared::start(&folder());
    let mut client = shared.client("one");
    let (task, more) = hang(&mut client, "fake");
    let listed = sessions_when(&shared, is(SharedState::Running));
    assert_eq!(listed.len(), 1);
    let SharedSession {
        agent,
        agent_name,
        session,
        title,
        client: by,
        ..
    } = &listed[0];
    let about = (&**agent, &**agent_name, &**session, &**title, by.as_deref());
    assert_eq!(
        about,
        ("fake", "The fake", "session-1", "hang", Some("one"))
    );

    let mut first = Viewer::new(&shared, session);
    let steer = with_delivery(&more, "steer");
    client.finish("mind the tests", steer.clone());
    first.read_until("Heard: mind the tests.");
    let mut second = Viewer::new(&shared, session);
    let taken = second.prompt(session, "and the docs");
    assert_eq!(
        taken["result"]["messageId"], "steered-and the docs",
        "{taken}"
    );
    // One that leaves ends nothing.
    let gone = Viewer::new(&shared, session);
    drop(gone);
    assert_eq!(
        second.ask("session/list", json!({}))["result"]["sessions"][0]["sessionId"],
        "session-1"
    );
    client.finish("wrap up", steer);
    let wanted = "hang\nmind the tests\nHeard: mind the tests. Heard: and the docs. Heard: wrap up. \
                  \nand the docs\nwrap up";
    for viewer in [&mut first, &mut second] {
        assert_eq!(viewer.read_until("Heard: wrap up."), wanted);
    }
    let (answer, about) = texts(&client.wait(&task)["result"]);
    assert_eq!(
        answer,
        "Heard: mind the tests. Heard: and the docs. Heard: wrap up."
    );
    assert_eq!(
        about,
        "session: session-1\nthe user has added: and the docs"
    );
    sessions_when(&shared, is(SharedState::Idle));
}

#[test]
fn a_viewer_answers_if_the_client_can_not_ask() {
    let shared = Shared::start(&folder());
    let mut client = shared.client("one");
    // With the list open, the question waits.
    let app = app(&shared);
    std::thread::spawn(move || app.follow_sessions(|_| true));
    client.capabilities = json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } });
    for (prompt, answer) in [
        ("permission", "permission: always"),
        ("form", "answer: \"me\""),
    ] {
        let task = client.start(prompt, json!({}));
        let listed = sessions_when(&shared, is(SharedState::Waiting));
        client.overview_when(|overview| overview["prompts"][0]["waits_for_answer"] == true);
        let mut viewer = Viewer::new(&shared, &listed[0].session);
        if prompt == "form" {
            let question = viewer.wait_for("elicitation/create");
            assert_eq!(question["params"]["sessionId"], *listed[0].session);
            let result = json!({ "action": "accept", "content": { "name": "me" } });
            viewer.send(json!({ "id": question["id"], "result": result }));
        } else {
            let question = viewer.wait_for("session/request_permission");
            viewer.answer(&question, "always");
        }
        let state = client.wait(&task);
        assert_eq!(texts(&state["result"]).0, answer, "{state}");
    }
}

#[test]
fn the_first_answer_counts_wherever_it_is_given() {
    let shared = Shared::start(&folder());
    let mut client = shared.client("one");
    client.finish("hello", json!({}));
    let more = json!({ "session": "session-1" });
    let mut viewer = Viewer::new(&shared, "session-1");
    // The viewer is first: the client's user is not asked any more.
    let task = client.start("permission", more.clone());
    let question = viewer.wait_for("session/request_permission");
    let state = client.wait(&task);
    assert_eq!(state["status"], "input_required", "{state}");
    viewer.answer(&question, "yes");
    let start = Instant::now();
    let state = loop {
        let state = client.request("tasks/get", json!({ "taskId": task }));
        if !["input_required", "working"].contains(&state["status"].as_str().unwrap()) {
            break state;
        }
        assert!(start.elapsed() < PATIENCE, "{state}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(texts(&state["result"]).0, "permission: yes");

    // The client is first.
    let task = client.start("permission", more);
    let question = viewer.wait_for("session/request_permission");
    let state = client.wait(&task);
    let key = state["inputRequests"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap();
    let answer = json!({ key: { "action": "accept", "content": { "decision": "no" } } });
    client.request(
        "tasks/update",
        json!({ "taskId": task, "inputResponses": answer }),
    );
    let withdrawn = viewer.wait_for("$/cancel_request");
    assert_eq!(withdrawn["params"]["requestId"], question["id"]);
    // Too late.
    viewer.answer(&question, "yes");
    assert_eq!(texts(&client.wait(&task)["result"]).0, "permission: no");
}

#[test]
fn a_viewer_can_cancel_and_the_caller_is_told() {
    let shared = Shared::start(&folder());
    let mut client = shared.client("one");
    let (task, more) = hang(&mut client, "fake");
    let mut viewer = Viewer::new(&shared, "session-1");
    let cancel = json!({ "method": "session/cancel", "params": { "sessionId": "session-1" } });
    viewer.send(cancel);
    let error = texts(&client.wait(&task)["result"]).0;
    assert!(
        error.contains("cancelled by the user, in the app"),
        "{error}"
    );
    loop {
        viewer.next();
        if viewer
            .shown
            .last()
            .is_some_and(|update| update["stopReason"] == "cancelled")
        {
            break;
        }
    }
    // A prompt of the viewer has a turn of its own, for which there is no caller.
    let taken = viewer.prompt("session-1", "go on");
    assert_eq!(taken["result"]["messageId"], "prompt-2", "{taken}");
    viewer.read_until("go on (prompt 2, small, edit)");
    let (answer, _) = finish_when_free(&mut client, "and now", &more);
    assert_eq!(answer, "and now (prompt 3, small, edit)");
    // One that can't be read does not block the session.
    let params = json!({ "sessionId": "session-1", "prompt": [1] });
    let refused = viewer.ask("session/prompt", params);
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let (answer, _) = finish_when_free(&mut client, "still there", &more);
    assert_eq!(answer, "still there (prompt 4, small, edit)");
}

#[test]
fn a_session_can_be_read_and_go_on_after_its_agent_has_ended() {
    let folder = folder();
    let repo = repository(&folder);
    let shared = Shared::start_with(&folder, &["--idle", "0.3"]);
    let mut client = shared.client("one");
    client.finish("where", json!({ "worktree": true, "cwd": repo }));
    // Somebody who looks does not keep the agent.
    let mut viewer = Viewer::new(&shared, "session-1");
    client.wait_for_end_of_agents();
    assert!(worktrees(&repo).is_empty());
    assert!(viewer.transcript().starts_with("where\n"));

    let params = json!({ "sessionId": "session-1", "configId": "model", "value": "large" });
    let set = viewer.ask("session/set_config_option", params);
    assert_eq!(
        set["result"]["configOptions"][0]["currentValue"], "large",
        "{set}"
    );
    client.wait_for_end_of_agents();
    viewer.prompt("session-1", "where");
    viewer.read_until("where\n");
    viewer.prompt("session-1", "hello");
    let said = viewer.read_until("(prompt 3, large, edit)");
    let folders: Vec<&str> = said
        .lines()
        .filter(|line| line.contains("worktrees"))
        .collect();
    assert_eq!((folders.len(), folders[0]), (2, folders[1]), "{said}");
    // Whoever comes now sees the same.
    let later = Viewer::new(&shared, "session-1");
    assert_eq!(later.transcript(), said);

    let unknown = viewer.prompt("session-9", "hello");
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
}

#[test]
fn who_stops_reading_holds_up_nobody() {
    let shared = Shared::start(&folder());
    let mut client = shared.client("one");
    client.finish("hello", json!({}));
    let mut viewer = Viewer::new(&shared, "session-1");
    // Says hello and wants the session, and then takes nothing.
    let mut stuck = app(&shared)
        .connect_for(Wants::Agent("fake".into()))
        .unwrap();
    let info = json!({ "name": "stuck", "version": "1" });
    let params = json!({ "protocolVersion": 2, "info": info, "capabilities": {} });
    let hello = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params });
    let params = json!({ "sessionId": "session-1", "cwd": "/" });
    let open = json!({ "jsonrpc": "2.0", "id": 2, "method": "session/resume", "params": params });
    writeln!(stuck, "{hello}\n{open}").unwrap();
    // More than the buffers of a connection hold.
    let long = "word ".repeat(400_000);
    for count in 2..8 {
        let (answer, _) = client.finish(&long, json!({ "session": "session-1" }));
        assert!(answer.ends_with(&format!("(prompt {count}, small, edit)")));
        viewer.read_until(&format!("(prompt {count}, small, edit)"));
    }
    let nothing = viewer.messages.recv_timeout(Duration::from_millis(10));
    assert!(matches!(nothing, Ok(_) | Err(RecvTimeoutError::Timeout)));
}

/// How many prompts wait in the queue.
fn waiting(overview: &Value) -> usize {
    let prompts = overview["prompts"].as_array().unwrap();
    prompts.iter().filter(|it| it["queued"] == true).count()
}

#[test]
fn who_cancels_or_closes_takes_back_what_waits() {
    let shared = Shared::start(&folder());
    let mut client = shared.client("one");
    for way in ["session/cancel", "session/close", "lost"] {
        let task = client.start("hang", json!({ "agent": "queues" }));
        let overview = client.overview_when(|it| it["prompts"][0]["session"].is_string());
        let session = overview["prompts"][0]["session"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut one = Viewer::of(&shared, "queues", &session);
        let mut other = Viewer::of(&shared, "queues", &session);
        let id = one.send_prompt(&session, "mine");
        client.overview_when(|overview| waiting(overview) == 1);
        other.send_prompt(&session, "theirs");
        client.overview_when(|overview| waiting(overview) == 2);
        let params = json!({ "sessionId": session });
        match way {
            "lost" => drop(one),
            "session/close" => assert!(one.ask(way, params)["result"].is_object()),
            _ => one.send(json!({ "method": way, "params": params })),
        }
        if way != "lost" {
            // Without its connection it can't be told.
            client.overview_when(|overview| waiting(overview) <= 1);
        }
        if way != "session/cancel" {
            // The turn of others goes on.
            let state = client.request("tasks/get", json!({ "taskId": task }));
            assert_eq!(state["status"], "working", "{way}");
            let cancel = json!({ "agent": "queues", "session": session });
            client.call("cancel_prompt", cancel);
        }
        client.wait(&task);
        let last = if way == "lost" { 3 } else { 2 };
        let said = other.read_until(&format!("theirs (prompt {last}, small, edit)"));
        assert_eq!(said.contains("mine"), way == "lost", "{way}: {said}");
        let _ = id;
        client.overview_when(|overview| overview["prompts"] == json!([]));
    }
}

#[test]
fn a_prompt_stays_with_the_agent_it_is_for() {
    let folder = folder();
    let shared = Shared::start(&folder);
    let mut client = shared.client("one");
    client.finish("hello", json!({}));
    let mut viewer = Viewer::new(&shared, "session-1");
    let profiles = folder.path().join("agents.json");
    let mut agents: Value =
        serde_json::from_str(&std::fs::read_to_string(&profiles).unwrap()).unwrap();
    let list = agents["agents"].as_array_mut().unwrap();
    list.retain(|agent| agent["id"] != "fake");
    let other = list.iter_mut().find(|agent| agent["id"] == "other");
    other.unwrap()["name"] = json!("Fake");
    std::fs::write(&profiles, agents.to_string()).unwrap();
    let refused = viewer.prompt("session-1", "hello");
    let why = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(why.contains("There is no agent `fake`"), "{refused}");
    let params = json!({ "sessionId": "session-1", "configId": "model", "value": "large" });
    let refused = viewer.ask("session/set_config_option", params);
    let why = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(why.contains("There is no agent `fake`"), "{refused}");
}

#[test]
fn who_looks_at_the_session_is_not_asked() {
    let folder = folder();
    permissions::allow(&folder, &["fake"]);
    let shared = Shared::start(&folder);
    let mut client = shared.client("one");
    let (_, more) = hang(&mut client, "fake");
    let mut viewer = Viewer::new(&shared, "session-1");
    client.finish("permission", with_delivery(&more, "steer"));
    viewer.read_until("permission: yes");
    // It has seen what was allowed, and no question.
    let call = viewer.shown.iter().find(|it| it["toolCallId"].is_string());
    assert_eq!(call.unwrap()["title"], "Clean up");
    assert_eq!(viewer.early.len(), 0, "{:?}", viewer.early);
    // Nor for its own prompt, which waits for the end.
    client.finish("wrap up", with_delivery(&more, "steer"));
    viewer.prompt("session-1", "permission");
    viewer.read_until("\nwrap up\npermission\npermission: yes");
    assert_eq!(viewer.early.len(), 0, "{:?}", viewer.early);
}

#[test]
fn a_renamed_session_leaves_the_hub_on_delete() {
    let shared = Shared::start(&folder());
    let mut client = shared.client("one");
    client.finish("hi", json!({"title":"First"}));
    let mut viewer = Viewer::unread(&shared, "fake");
    assert_eq!(
        viewer.ask("session/list", json!({}))["result"]["sessions"][0]["title"],
        "First"
    );
    // A viewer gets the title on replay and subsequent changes live.
    viewer.ask(
        "session/resume",
        json!({"sessionId":"session-1","cwd":"/","replayFrom":{"type":"start"}}),
    );
    assert!(viewer.shown.iter().any(|u| u["title"] == "First"));
    let renamed = client.call(
        "set_session",
        json!({"agent":"fake","session":"session-1","title":"Second"}),
    );
    assert_eq!(renamed["isError"], false, "{renamed}");
    assert_eq!(
        viewer.ask("session/list", json!({}))["result"]["sessions"][0]["title"],
        "Second"
    );
    assert!(viewer.shown.iter().any(|u| u["title"] == "Second"));
    // The app follows the lobby and needs a change even when its list becomes empty.
    let app = app(&shared);
    let (tx, seen) = channel();
    std::thread::spawn(move || {
        app.follow_sessions(|sessions| tx.send(sessions.len()).is_ok() && !sessions.is_empty())
    });
    assert_eq!(seen.recv_timeout(PATIENCE).unwrap(), 1);
    let deleted = client.call(
        "set_session",
        json!({"agent":"fake","session":"session-1","remove":true}),
    );
    assert_eq!(deleted["isError"], false, "{deleted}");
    assert_eq!(seen.recv_timeout(PATIENCE).unwrap(), 0);
    assert_eq!(
        viewer.ask("session/list", json!({}))["result"]["sessions"],
        json!([])
    );
    let answer = viewer.ask(
        "session/resume",
        json!({"sessionId":"session-1","cwd":"/","replayFrom":{"type":"start"}}),
    );
    assert!(answer.get("error").is_some(), "{answer}");
}
