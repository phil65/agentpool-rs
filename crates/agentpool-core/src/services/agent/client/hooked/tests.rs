//! Both sides in JSON, with real commands of `sh` as hooks.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use smol::future::or;

use super::*;
use crate::services::agent::AgentLaunchTarget;

const PATIENCE: Duration = Duration::from_secs(20);

struct Wire {
    client: Channel,
    agent: Channel,
    folder: tempfile::TempDir,
    /// Dropped, the connection is over.
    connection: smol::Task<()>,
}

fn started_with(command: &str) -> Value {
    json!({ "type": "custom", "command": command })
}

fn setup(folder: &Path) -> HookSetup {
    HookSetup {
        file: folder.join("hooks.json"),
        agent_id: Some("codex".into()),
        agent_name: Some("Codex".into()),
        recent: None,
        wire: None,
        runner: None,
        agents: folder.join("agents.json"),
        target: Some(AgentLaunchTarget::Profile {
            name: "Codex".into(),
            command: "x".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
        }),
        permits: None,
    }
}

impl Wire {
    /// With these hooks and the open sessions `a` and `b`, in the folder of the hooks.
    async fn new(hooks: Value) -> Self {
        Self::with(hooks, None).await
    }

    async fn with(hooks: Value, recent: Option<Recent>) -> Self {
        Self::set_up(hooks, |setup| setup.recent = recent).await
    }

    async fn set_up(hooks: Value, change: impl FnOnce(&mut HookSetup)) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let (client, outside) = Channel::duplex();
        let (agent, inside) = Channel::duplex();
        let mut setup = setup(folder.path());
        change(&mut setup);
        let relay = Relay::new(setup);
        let mut wire = Self {
            client,
            agent,
            folder,
            connection: smol::spawn(carry(outside, inside, relay)),
        };
        for (id, session) in [(1, "a"), (2, "b")] {
            let params = json!({ "cwd": wire.folder.path() });
            wire.client(json!({ "id": id, "method": "session/new", "params": params }));
            wire.at_agent().await;
            wire.agent(json!({ "id": id, "result": { "sessionId": session } }));
            wire.at_client().await;
        }
        wire.write(&hooks.to_string());
        wire
    }

    /// Whole files take the place of the old one, so that the change shows even at the same time.
    fn write(&self, hooks: &str) {
        let new = self.path("new");
        std::fs::write(&new, hooks).unwrap();
        std::fs::rename(new, self.path("hooks.json")).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn client(&self, message: Value) {
        send(&self.client, message);
    }

    fn agent(&self, message: Value) {
        send(&self.agent, message);
    }

    async fn at_client(&mut self) -> Value {
        next(&mut self.client).await.expect("a message")
    }

    async fn at_agent(&mut self) -> Value {
        next(&mut self.agent).await.expect("a message")
    }

    /// Nothing comes on either side for a while.
    async fn assert_quiet(&mut self) {
        let quiet = async {
            smol::Timer::after(Duration::from_millis(150)).await;
            None
        };
        let (client, agent) = (next(&mut self.client), next(&mut self.agent));
        assert_eq!(or(or(client, agent), quiet).await, None);
    }

    fn say(&self, session: &str, text: &str) {
        self.update(
            session,
            json!({
                "sessionUpdate": "agent_message_chunk", "messageId": "m",
                "content": { "type": "text", "text": text },
            }),
        );
    }

    fn update(&self, session: &str, update: Value) {
        let params = json!({ "sessionId": session, "update": update });
        self.agent(json!({ "method": "session/update", "params": params }));
    }

    fn state(&self, session: &str, state: &str) {
        self.update(
            session,
            json!({ "sessionUpdate": "state_update", "state": state }),
        );
    }

    fn prompt(&self, id: u64, session: &str, text: &str) {
        let prompt = json!([{ "type": "text", "text": text }]);
        let params = json!({ "sessionId": session, "prompt": prompt });
        self.client(json!({ "id": id, "method": "session/prompt", "params": params }));
    }

    fn ask(&self, id: Value, session: &str) {
        self.agent(
            json!({ "id": id, "method": "session/request_permission", "params": {
            "sessionId": session,
            "subject": { "type": "tool_call", "toolCall": { "toolCallId": "t" } },
            "options": [
                { "optionId": "always", "kind": "allow_always" },
                { "optionId": "yes", "kind": "allow_once" },
                { "optionId": "no", "kind": "reject_once" },
            ],
        } }),
        );
    }

    fn cancel(&self, session: &str) {
        let params = json!({ "sessionId": session });
        self.client(json!({ "method": "session/cancel", "params": params }));
    }

    /// The process that a command has written into `file`.
    fn process(&self, file: &str) -> rustix::process::Pid {
        let path = self.path(file);
        let read = || std::fs::read_to_string(&path).ok()?.trim().parse().ok();
        rustix::process::Pid::from_raw(wait_for(file, read)).unwrap()
    }
}

fn send(channel: &Channel, mut message: Value) {
    message["jsonrpc"] = "2.0".into();
    let message = serde_json::from_value(message).unwrap();
    let frame = TransportFrame::Single(message);
    channel.tx.unbounded_send(frame).unwrap();
}

/// `None` if the other side has closed.
async fn next(channel: &mut Channel) -> Option<Value> {
    let late = async {
        smol::Timer::after(PATIENCE).await;
        panic!("no message");
    };
    match or(channel.rx.next(), late).await? {
        TransportFrame::Single(message) => {
            let mut message = serde_json::to_value(message).unwrap();
            message.as_object_mut().unwrap().remove("jsonrpc");
            Some(message)
        }
        other => panic!("{other:?}"),
    }
}

fn wait_for<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(start.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_end(process: rustix::process::Pid) {
    let is_gone = || {
        rustix::process::test_kill_process(process)
            .is_err()
            .then_some(())
    };
    wait_for("the process still runs", is_gone);
}

fn text(message: &Value) -> &Value {
    &message["params"]["update"]["content"]["text"]
}

const PERMISSION: &str = r#".message.method == "session/request_permission""#;
/// Writes the processes of the shell and of one that it has started.
const HANG: &str = "sleep 60 & echo $! > child; echo $$ > shell; wait";

#[test]
fn without_hooks_everything_passes() {
    smol::block_on(async {
        let mut wire = Wire::new(json!([])).await;
        std::fs::remove_file(wire.path("hooks.json")).unwrap();
        wire.prompt(3, "a", "hi");
        assert_eq!(wire.at_agent().await["id"], 3);
        for text in ["1", "2", "3"] {
            wire.say("a", text);
        }
        for expected in ["1", "2", "3"] {
            assert_eq!(text(&wire.at_client().await), expected);
        }
    });
}

#[test]
fn a_held_message_holds_only_its_session_in_its_direction() {
    smol::block_on(async {
        let wait = "until [ -e go ]; do sleep 0.02; done";
        let hook = json!({ "id": "h", "when": PERMISSION, "run": wait, "wait": true });
        let mut wire = Wire::new(json!([hook])).await;
        wire.ask(json!("q"), "a");
        wire.say("a", "after it");
        wire.say("a", "and that");
        wire.say("b", "other session");
        wire.agent(json!({ "method": "quota/status_update", "params": {} }));
        // Session b and notifications without a session run in separate lanes.
        let mut free = [wire.at_client().await, wire.at_client().await];
        if free[0]["method"] == "quota/status_update" {
            free.swap(0, 1);
        }
        assert_eq!(text(&free[0]), "other session");
        assert_eq!(free[1]["method"], "quota/status_update");
        wire.prompt(3, "a", "other direction");
        assert_eq!(wire.at_agent().await["id"], 3);
        wire.assert_quiet().await;
        std::fs::write(wire.path("go"), "").unwrap();
        assert_eq!(wire.at_client().await["id"], "q");
        assert_eq!(text(&wire.at_client().await), "after it");
        assert_eq!(text(&wire.at_client().await), "and that");
    });
}

#[test]
fn a_cancel_passes_and_ends_what_holds_the_session() {
    smol::block_on(async {
        let hook = json!({ "id": "h", "when": PERMISSION, "run": HANG, "wait": true });
        let mut wire = Wire::new(json!([hook])).await;
        wire.ask(json!(7), "a");
        wire.ask(json!(8), "a");
        wire.say("a", "after it");
        let (shell, child) = (wire.process("shell"), wire.process("child"));
        // Not that of another session
        wire.cancel("b");
        assert_eq!(wire.at_agent().await["params"]["sessionId"], "b");
        wire.assert_quiet().await;

        wire.cancel("a");
        let cancel = wire.at_agent().await;
        assert_eq!(cancel["method"], "session/cancel");
        for id in [8, 7] {
            let refused = json!({ "outcome": { "outcome": "cancelled" } });
            assert_eq!(
                wire.at_agent().await,
                json!({ "id": id, "result": refused })
            );
        }
        assert_eq!(text(&wire.at_client().await), "after it");
        wait_for_end(shell);
        wait_for_end(child);
    });
}

#[test]
fn a_held_prompt_does_not_start_after_the_cancel() {
    smol::block_on(async {
        let when = r#".message.method | . == "session/prompt" or . == "session/set_config_option""#;
        let hook = json!({ "id": "h", "when": when, "run": HANG, "wait": true });
        let mut wire = Wire::new(json!([hook])).await;
        wire.prompt(3, "a", "one");
        wire.prompt(4, "a", "two");
        wire.process("child");
        wire.cancel("a");
        assert_eq!(wire.at_agent().await["method"], "session/cancel");
        for id in [4, 3] {
            let refused = wire.at_client().await;
            assert_eq!(
                (&refused["id"], &refused["error"]["code"]),
                (&json!(id), &json!(-32800))
            );
        }
        // What does not end with a turn goes on
        let params = json!({ "sessionId": "a", "configId": "model" });
        std::fs::remove_file(wire.path("child")).unwrap();
        wire.client(json!({ "id": 5, "method": "session/set_config_option", "params": params }));
        wire.process("child");
        wire.cancel("a");
        assert_eq!(wire.at_agent().await["method"], "session/cancel");
        assert_eq!(wire.at_agent().await["id"], 5);
        wire.assert_quiet().await;
    });
}

#[test]
fn a_held_request_can_be_withdrawn() {
    smol::block_on(async {
        let hook = json!({ "id": "h", "when": PERMISSION, "run": HANG, "wait": true });
        let mut wire = Wire::new(json!([hook])).await;
        let withdraw =
            |id: u64| json!({ "method": "$/cancel_request", "params": { "requestId": id } });
        wire.ask(json!(7), "a");
        wire.ask(json!(8), "a");
        let child = wire.process("child");
        for id in [8, 7] {
            wire.agent(withdraw(id));
            let refused = wire.at_agent().await;
            assert_eq!(
                (&refused["id"], &refused["error"]["code"]),
                (&json!(id), &json!(-32800))
            );
        }
        wait_for_end(child);
        // The client only hears of what it knows
        wire.write("[]");
        wire.ask(json!(9), "a");
        wire.agent(withdraw(9));
        assert_eq!(wire.at_client().await["id"], 9);
        assert_eq!(wire.at_client().await["method"], "$/cancel_request");
    });
}

#[test]
fn a_command_answers_permissions() {
    let say = |answer: Value| format!("echo '{answer}'");
    let outcome =
        |option: &str| json!({ "outcome": { "outcome": "selected", "optionId": option } });
    let cases = [
        (say(json!({ "decision": "allow" })), outcome("yes")),
        (say(json!({ "decision": "deny" })), outcome("no")),
        ("echo no >&2; exit 2".into(), outcome("no")),
        (
            say(json!({ "result": outcome("always") })),
            outcome("always"),
        ),
    ];
    smol::block_on(async {
        for (run, expected) in cases {
            let hook = json!({ "id": "h", "when": PERMISSION, "run": run, "wait": true });
            let after =
                json!({ "id": "after", "when": PERMISSION, "run": "touch after", "wait": true });
            let mut wire = Wire::new(json!([hook, after])).await;
            // Numbers and texts are different IDs
            for id in [json!(1), json!("1")] {
                wire.ask(id.clone(), "a");
                assert_eq!(
                    wire.at_agent().await,
                    json!({ "id": id, "result": expected })
                );
            }
            assert!(!wire.path("after").exists());
            wire.say("a", "next");
            assert_eq!(text(&wire.at_client().await), "next");
        }
    });
}

#[test]
fn a_command_refuses_other_requests_with_its_reason() {
    smol::block_on(async {
        let when = r#".message.method == "session/prompt""#;
        let run = r#"jq -e '.message.params.prompt[0].text == "secret"' > /dev/null || exit 0
            echo "not that" >&2; exit 2"#;
        let hook = json!({ "id": "guard", "when": when, "run": run, "wait": true });
        let mut wire = Wire::new(json!([hook])).await;
        wire.prompt(3, "a", "secret");
        let refused = wire.at_client().await;
        let error = json!({ "code": -32600, "message": "Refused by the hook `guard`: not that" });
        assert_eq!(refused, json!({ "id": 3, "error": error }));
        wire.prompt(4, "a", "fine");
        assert_eq!(wire.at_agent().await["id"], 4);
    });
}

#[test]
fn messages_can_be_changed_and_keep_their_id() {
    smol::block_on(async {
        let when = r#".message.method == "session/prompt""#;
        let set = r#".message | .params.prompt[0].text += " (set, \($m))""#;
        let set = format!(". as $all | $all.match as $m | $all | {set}");
        let run =
            r#"jq -c '{message: (.message | .id = 99 | .params.prompt[0].text += " (run)")}'"#;
        let mut wire = Wire::new(json!([
            { "id": "set", "when": format!("{when} and \"why\""), "set": set },
            { "id": "run", "when": when, "run": run, "wait": true },
            { "id": "other kind", "when": when, "set": "{method: \"x\"} | del(.method)" },
            { "id": "see", "when": format!("{when} and .message.params.prompt[0].text"),
              "run": "jq -r '.message.params.prompt[0].text' > seen" },
        ]))
        .await;
        wire.prompt(3, "a", "hi");
        let prompt = wire.at_agent().await;
        assert_eq!(prompt["id"], 3);
        let expected = "hi (set, true) (run)";
        assert_eq!(prompt["params"]["prompt"][0]["text"], expected);
        let seen = wire.path("seen");
        let read = || {
            std::fs::read_to_string(&seen)
                .ok()
                .filter(|text| text.ends_with('\n'))
        };
        assert_eq!(wait_for("seen", read).trim(), expected);
        // The response finds the changed request
        let hook = json!([{ "id": "r", "when": ".request.params.prompt[0].text",
            "set": ".match as $was | .message | .result.was = $was" }]);
        wire.write(&hook.to_string());
        wire.agent(json!({ "id": 3, "result": {} }));
        let expected = json!({ "id": 3, "result": { "was": expected } });
        assert_eq!(wire.at_client().await, expected);
    });
}

#[test]
fn a_hook_knows_the_tool_call_of_a_command() {
    smol::block_on(async {
        let when = format!(r#"{PERMISSION} and (.tool.rawInput | tostring | test("git push"))"#);
        let hook = json!({ "id": "no", "when": when, "run": "exit 2", "wait": true });
        let mut wire = Wire::new(json!([hook])).await;
        wire.update(
            "a",
            json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "t",
                "rawInput": { "command": "git push" },
            }),
        );
        wire.at_client().await;
        // The command as it is shown can be another one than the agent has written.
        let subject =
            json!({ "type": "command", "command": "push", "cwd": "/", "toolCallId": "t" });
        let options = json!([{ "optionId": "no", "kind": "reject_once" }]);
        let params = json!({ "sessionId": "a", "subject": subject, "options": options });
        wire.agent(json!({ "id": 7, "method": "session/request_permission", "params": params }));
        let refused = json!({ "outcome": { "outcome": "selected", "optionId": "no" } });
        assert_eq!(wire.at_agent().await, json!({ "id": 7, "result": refused }));
    });
}

#[test]
fn a_hook_that_fails_stops_nothing() {
    smol::block_on(async {
        let hook = |id: &str, run: &str| json!({ "id": id, "when": PERMISSION, "run": run, "wait": true, "timeout": 0.3 });
        let mut wire = Wire::new(json!([
            hook("fails", "exit 3"),
            hook("late", HANG),
            hook("gone", "no-such-command"),
            hook("talks", "echo hello"),
            hook("babbles", "echo '{\"decision\": \"perhaps\"}'"),
            { "id": "filter", "when": ".message | .x.y.z | test(\"a\")", "run": "touch filter" },
        ]))
        .await;
        wire.ask(json!(7), "a");
        assert_eq!(wire.at_client().await["id"], 7);
        wait_for_end(wire.process("child"));
        let outcome = |id: &str| {
            let runs = crate::hooks::runs(&wire.path("hooks.json"), id);
            let run = runs.last().unwrap();
            assert_eq!(
                (run.agent.as_deref(), run.session.as_deref()),
                (Some("codex"), Some("a"))
            );
            run.outcome.clone()
        };
        assert_eq!(outcome("fails"), "failed with exit status: 3");
        assert_eq!(outcome("late"), "was killed after 300ms");
        assert_eq!(
            outcome("gone"),
            "failed with exit code 127: there is no such command"
        );
        assert_eq!(outcome("talks"), "let the message go on");
        assert_eq!(outcome("babbles"), "printed JSON that is no answer");
        assert_eq!(
            outcome("filter"),
            "did not fire: its filter fails on some messages"
        );
        assert!(!wire.path("filter").exists());
    });
}

#[test]
fn an_endless_filter_is_turned_off() {
    smol::block_on(async {
        let endless = json!({ "id": "endless", "when": "last(repeat(1))", "run": "true" });
        let mut wire = Wire::new(json!([endless])).await;
        for _ in 0..3 {
            wire.say("a", "slow");
        }
        for _ in 0..3 {
            wire.at_client().await;
        }
        let start = Instant::now();
        for _ in 0..20 {
            wire.say("a", "fast");
            wire.at_client().await;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
    });
}

#[test]
fn broken_files_and_entries_break_nothing() {
    smol::block_on(async {
        let good = json!({ "id": "good", "when": PERMISSION, "run": "exit 2", "wait": true });
        let mut wire = Wire::new(json!([
            { "id": "broken", "when": ".a[", "run": "true" },
            { "id": "typo", "wen": ".", "run": "true" },
            { "when": ".", "run": "true" },
            7,
            { "id": "off", "when": ".", "set": "{}", "disabled": true },
            good,
            { "id": "good", "when": ".", "set": "{}" },
        ]))
        .await;
        for file in [None, Some("[{"), Some("{}")] {
            if let Some(file) = file {
                wire.write(file);
            }
            wire.ask(json!(7), "a");
            assert_eq!(wire.at_agent().await["result"]["outcome"]["optionId"], "no");
        }
        wire.write("");
        wire.ask(json!(7), "a");
        assert_eq!(wire.at_client().await["id"], 7);
    });
}

#[test]
fn the_filter_sees_what_is_known_around_a_message() {
    smol::block_on(async {
        let hook = json!({ "id": "log", "when": "true", "run": "cat >> log; echo >> log" });
        let mut wire = Wire::new(json!([hook])).await;
        wire.prompt(3, "a", "hi");
        wire.at_agent().await;
        // Not the end of this turn, but news from before it
        wire.state("a", "idle");
        wire.agent(json!({ "id": 3, "result": { "messageId": "p" } }));
        wire.state("a", "running");
        wire.say("a", "Hel");
        wire.say("a", "lo");
        let tool = |mut update: Value| {
            update["sessionUpdate"] = "tool_call_update".into();
            update["toolCallId"] = "t".into();
            update
        };
        wire.update(
            "a",
            tool(json!({ "title": "Run", "rawInput": { "command": "ls" } })),
        );
        wire.update("a", tool(json!({ "status": "completed", "title": null })));
        wire.ask(json!(7), "a");
        wire.state("a", "idle");
        for _ in 0..9 {
            wire.at_client().await;
        }
        let log = wire.path("log");
        let lines = || {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            // `cat` first, so the last line is not whole yet
            (text.matches('\n').count() == 10).then(|| text.lines().map(str::to_owned).collect())
        };
        let lines: Vec<String> = wait_for("the log", lines);
        // In the order of the messages, also from different sides
        let mut lines = lines
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        let prompt = lines.next().unwrap();
        assert_eq!(prompt["from"], "client");
        assert_eq!(prompt["agent"], json!({ "id": "codex", "name": "Codex" }));
        assert_eq!(
            prompt["session"],
            json!({ "id": "a", "cwd": wire.folder.path() })
        );
        assert_eq!(prompt["message"]["jsonrpc"], "2.0");
        assert_eq!(prompt["match"], true);
        assert_eq!(
            (&prompt["request"], &prompt["tool"]),
            (&Value::Null, &Value::Null)
        );
        assert_eq!(lines.next().unwrap()["text"], Value::Null);
        let response = lines.next().unwrap();
        assert_eq!(response["request"]["method"], "session/prompt");
        assert_eq!(response["session"]["id"], "a");
        let mut lines = lines.skip(4);
        let call = json!({ "toolCallId": "t", "title": null, "rawInput": { "command": "ls" },
            "status": "completed" });
        assert_eq!(lines.next().unwrap()["tool"], call);
        let question = lines.next().unwrap();
        assert_eq!(
            (&question["tool"], &question["text"]),
            (&call, &Value::Null)
        );
        assert_eq!(lines.next().unwrap()["text"], "Hello");
    });
}

#[test]
fn the_past_of_one_session_hides_no_subagent_of_another() {
    smol::block_on(async {
        let hook = json!({ "id": "log", "when": ".text", "run": "jq -c .text >> log" });
        let mut wire = Wire::new(json!([hook])).await;
        let subagent = |of: &str, id: &str| {
            wire.update(
                of,
                json!({ "sessionUpdate": "subagent_update", "sessionId": id }),
            );
        };
        subagent("a", "live");
        let from = json!({ "type": "start" });
        let params = json!({ "sessionId": "old", "cwd": wire.folder.path(), "replayFrom": from });
        wire.client(json!({ "id": 3, "method": "session/resume", "params": params }));
        subagent("old", "past");
        // A circle of sessions
        subagent("past", "old");
        assert_eq!(wire.at_agent().await["method"], "session/resume");
        for session in ["past", "live"] {
            wire.say(session, session);
            wire.state(session, "idle");
        }
        for _ in 0..7 {
            wire.at_client().await;
        }
        let read = || std::fs::read_to_string(wire.path("log")).ok();
        let read = || read().filter(|log| log.ends_with('\n'));
        assert_eq!(wait_for("the log", read), "\"live\"\n");
    });
}

#[test]
fn text_that_the_agent_clears_is_gone() {
    smol::block_on(async {
        let hook = json!({ "id": "log", "when": ".text", "run": "jq -c .text >> log" });
        let mut wire = Wire::new(json!([hook])).await;
        wire.say("a", "draft");
        let message = json!({ "sessionUpdate": "agent_message", "messageId": "m" });
        let mut cleared = message.clone();
        cleared["content"] = Value::Null;
        wire.update("a", cleared);
        wire.say("a", "final");
        // Says nothing of the text
        wire.update("a", message);
        wire.state("a", "idle");
        for _ in 0..5 {
            wire.at_client().await;
        }
        let read = || std::fs::read_to_string(wire.path("log")).ok();
        let read = || read().filter(|log| log.ends_with('\n'));
        assert_eq!(wait_for("the log", read), "\"final\"\n");
    });
}

#[test]
fn the_past_fires_nothing() {
    smol::block_on(async {
        let hook = json!({ "id": "log", "when": ".message.params.update",
            "run": "jq -c .text >> log" });
        let mut wire = Wire::new(json!([hook])).await;
        let from = json!({ "type": "start" });
        let params = json!({ "sessionId": "old", "cwd": wire.folder.path(), "replayFrom": from });
        wire.client(json!({ "id": 3, "method": "session/resume", "params": params }));
        wire.at_agent().await;
        wire.state("old", "running");
        wire.say("old", "past");
        wire.say("its subagent", "past");
        wire.state("old", "idle");
        wire.update("old", json!({ "sessionUpdate": "replay_complete" }));
        // How it is now, but nothing has ended
        wire.state("old", "idle");
        wire.agent(json!({ "id": 3, "result": {} }));
        for _ in 0..7 {
            wire.at_client().await;
        }
        wire.state("old", "running");
        wire.say("old", "new");
        wire.state("old", "idle");
        for _ in 0..3 {
            wire.at_client().await;
        }
        let log = wire.path("log");
        let lines = || {
            let log = std::fs::read_to_string(&log).unwrap_or_default();
            (log.lines().count() >= 3).then_some(log)
        };
        assert_eq!(wait_for("the log", lines), "null\nnull\n\"new\"\n");
    });
}

#[test]
fn a_hook_can_cancel_the_turn() {
    smol::block_on(async {
        let run = "until [ -e go ]; do sleep 0.02; done; rm go; echo '{\"cancel\": true}'";
        let when = r#".message.params.update.content.text == "bad""#;
        let mut wire = Wire::new(json!([{ "id": "stop", "when": when, "run": run }])).await;
        wire.prompt(3, "a", "hi");
        wire.at_agent().await;
        wire.say("a", "bad");
        wire.at_client().await;
        std::fs::write(wire.path("go"), "").unwrap();
        let cancel = json!({ "method": "session/cancel", "params": { "sessionId": "a" } });
        assert_eq!(wire.at_agent().await, cancel);

        // Too late: the next turn is not meant
        wire.say("a", "bad");
        wire.state("a", "idle");
        wire.prompt(4, "a", "next");
        for _ in 0..2 {
            wire.at_client().await;
        }
        assert_eq!(wire.at_agent().await["id"], 4);
        std::fs::write(wire.path("go"), "").unwrap();
        wire.assert_quiet().await;

        // A held question is refused with it, and a held prompt never comes to the agent
        let cancel_it = "echo '{\"cancel\": true}'";
        wire.write(
            &json!([{ "id": "h", "when": ".message.id", "run": cancel_it, "wait": true }])
                .to_string(),
        );
        wire.ask(json!(7), "a");
        assert_eq!(wire.at_agent().await, cancel);
        assert_eq!(
            wire.at_agent().await["result"]["outcome"]["outcome"],
            "cancelled"
        );
        wire.prompt(5, "b", "hi");
        assert_eq!(wire.at_client().await["error"]["code"], -32800);
        wire.assert_quiet().await;
    });
}

#[test]
fn the_cancel_itself_can_only_be_seen() {
    smol::block_on(async {
        let run = "cat > seen; exit 2";
        let when = r#".message.method == "session/cancel""#;
        let hooks = json!([{ "id": "h", "when": when, "run": run, "set": "{}", "wait": true }]);
        let mut wire = Wire::new(hooks).await;
        wire.cancel("a");
        assert_eq!(wire.at_agent().await["method"], "session/cancel");
        wait_for("seen", || wire.path("seen").exists().then_some(()));
        wire.assert_quiet().await;
    });
}

#[test]
fn what_runs_ends_with_the_connection() {
    smol::block_on(async {
        let held = json!({ "id": "held", "when": PERMISSION, "run": HANG, "wait": true });
        let mut wire = Wire::new(json!([held])).await;
        wire.ask(json!(7), "a");
        wire.say("a", "last words");
        let child = wire.process("child");
        wire.agent.tx.close_channel();
        // The question is over, but nothing else is lost
        assert_eq!(text(&wire.at_client().await), "last words");
        assert_eq!(next(&mut wire.client).await, None);
        wait_for_end(child);

        let beside = json!({ "id": "beside", "when": PERMISSION, "run": HANG });
        let mut wire = Wire::new(json!([beside])).await;
        wire.ask(json!(7), "a");
        wire.at_client().await;
        let (shell, child) = (wire.process("shell"), wire.process("child"));
        drop(wire.connection);
        wait_for_end(shell);
        wait_for_end(child);
    });
}

#[test]
fn the_last_messages_are_kept() {
    smol::block_on(async {
        let recent = Recent::default();
        let mut wire = Wire::with(json!([]), Some(recent.clone())).await;
        wire.prompt(3, "a", "hi");
        wire.at_agent().await;
        for text in ["1", "2", "3"] {
            wire.say("a", text);
            wire.say("b", text);
        }
        wire.state("a", "idle");
        for _ in 0..7 {
            wire.at_client().await;
        }
        let of_a = recent.messages(Some("a"));
        // The session itself, the prompt, the last chunk and the end
        assert_eq!(of_a.len(), 4);
        assert_eq!(of_a[1]["message"]["method"], "session/prompt");
        assert_eq!(
            of_a[2]["message"]["params"]["update"]["content"]["text"],
            "3"
        );
        assert_eq!(of_a[3]["text"], "123");
        // Also the two requests for sessions
        assert_eq!(recent.messages(None).len(), 8);
    });
}

/// What the hooks cost for each chunk of a text: `cargo test -p agentpool-core cost_of -- --ignored
/// --nocapture`.
#[test]
#[ignore = "only measures"]
fn cost_of_a_chunk() {
    const CHUNKS: u32 = 10_000;
    let hook = |id: usize| {
        let command = "(.tool.rawInput.command | tostring | test(\"rm -rf\"))";
        let when = format!("{PERMISSION} and {command}");
        json!({ "id": format!("h{id}"), "when": when, "run": "true", "wait": true })
    };
    let hooks = |count: usize| Value::Array((0..count).map(hook).collect());
    for (name, hooks, recent) in [
        ("only passed on", Value::Null, None),
        ("no hooks", hooks(0), None),
        ("last messages kept", hooks(0), Some(Recent::default())),
        ("1 hook", hooks(1), None),
        ("10 hooks", hooks(10), None),
    ] {
        smol::block_on(async {
            let is_plain = hooks.is_null();
            let mut wire = Wire::with(hooks, recent).await;
            if is_plain {
                // What the test itself takes
                let (client, outside) = Channel::duplex();
                let (agent, mut inside) = Channel::duplex();
                (wire.client, wire.agent) = (client, agent);
                wire.connection = smol::spawn(async move {
                    while let Some(frame) = inside.rx.next().await {
                        let _ = outside.tx.unbounded_send(frame);
                    }
                });
            }
            // One at a time is how they come, all at once is the most there can be
            for at_once in [1, CHUNKS] {
                let start = Instant::now();
                for _ in 0..CHUNKS / at_once {
                    for _ in 0..at_once {
                        wire.say("a", "a few words ");
                    }
                    for _ in 0..at_once {
                        wire.at_client().await;
                    }
                }
                let each = start.elapsed() / CHUNKS;
                println!("{name}, {at_once} at once: {each:?} for each");
            }
        });
    }
}

/// Those that write the file and have a turn run, and ask in it.
impl Wire {
    /// Without hooks and with a turn in `a`.
    async fn allowing() -> Self {
        let mut wire = Self::new(json!([])).await;
        wire.write_agents(json!([agent(json!({}))]));
        wire.run("a").await;
        wire
    }

    fn write_agents(&self, agents: Value) {
        let file = json!({ "agents": agents }).to_string();
        std::fs::write(self.path("agents.json"), file).unwrap();
    }

    async fn run(&mut self, session: &str) {
        self.prompt(3, session, "go");
        assert_eq!(self.at_agent().await["method"], "session/prompt");
        self.agent(json!({ "id": 3, "result": { "messageId": "p" } }));
        self.state(session, "running");
        self.at_client().await;
        self.at_client().await;
    }

    async fn update_seen(&mut self, session: &str, kind: &str, more: Value) {
        let mut update = json!({ "sessionUpdate": kind });
        for (key, value) in more.as_object().unwrap() {
            update[key] = value.clone();
        }
        self.update(session, update);
        self.at_client().await;
    }

    fn ask_about(&self, session: &str, subject: Value) {
        let params = json!({ "sessionId": session, "subject": subject, "options": [
            { "optionId": "always", "kind": "allow_always" },
            { "optionId": "yes", "kind": "allow_once" },
            { "optionId": "no", "kind": "reject_once" },
        ] });
        self.agent(json!({ "id": 7, "method": "session/request_permission", "params": params }));
    }

    /// Ask to run something, and say who gets that: `None` is the user.
    async fn asked(&mut self, session: &str) -> Option<String> {
        self.ask_about(session, execute("t"));
        self.decided().await
    }

    /// What the agent hears, or `None` if the user is asked.
    async fn decided(&mut self) -> Option<String> {
        // It learns of the call that was allowed before the agent hears of it.
        let (agent, client) = (next(&mut self.agent), next(&mut self.client));
        let mut message = or(agent, client).await.unwrap();
        if message["method"] == "session/update" {
            message = self.at_agent().await;
        }
        assert_eq!(message["id"], 7);
        if message["method"].is_string() {
            return None;
        }
        // If that was seen first, the update is still there.
        let _ = self.client.rx.next().now_or_never();
        let option = message["result"]["outcome"]["optionId"].as_str();
        Some(option.expect("an option").to_owned())
    }
}

fn agent(more: Value) -> Value {
    let mut agent = json!({
        "id": "codex", "name": "Codex", "source": started_with("x"), "permissions": "allow",
    });
    for (key, value) in more.as_object().unwrap() {
        agent[key] = value.clone();
    }
    agent
}

fn execute(call: &str) -> Value {
    json!({ "type": "tool_call", "toolCall": { "toolCallId": call, "kind": "execute" } })
}

#[test]
fn a_permission_is_allowed_if_the_file_says_so_of_this_agent() {
    smol::block_on(async {
        let mut wire = Wire::allowing().await;
        wire.ask_about("a", execute("t"));
        let yes = json!({ "outcome": { "outcome": "selected", "optionId": "yes" } });
        assert_eq!(wire.at_agent().await, json!({ "id": 7, "result": yes }));
        let update = json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "t", "kind": "execute",
        });
        assert_eq!(wire.at_client().await["params"]["update"], update);

        let allowed = agent(json!({}));
        for unclear in [
            json!([agent(json!({ "permissions": "ask" }))]),
            json!([agent(json!({ "permissions": "yes" }))]),
            json!([agent(json!({ "id": "other" }))]),
            json!([agent(json!({ "disabled": true }))]),
            json!([agent(json!({ "source": started_with("y") }))]),
            // The first one is started.
            json!([agent(json!({ "permissions": "ask" })), allowed]),
            json!([]),
        ] {
            wire.write_agents(unclear.clone());
            assert_eq!(wire.asked("a").await, None, "{unclear}");
        }
        std::fs::remove_file(wire.path("agents.json")).unwrap();
        assert_eq!(wire.asked("a").await, None);
        // It counts at once.
        wire.write_agents(json!([allowed]));
        assert_eq!(wire.asked("a").await.as_deref(), Some("yes"));
    });
}

#[test]
fn nothing_is_allowed_without_a_turn() {
    smol::block_on(async {
        let mut wire = Wire::allowing().await;
        // Not begun by a prompt
        wire.state("b", "running");
        wire.at_client().await;
        assert_eq!(wire.asked("b").await, None);
        wire.state("a", "idle");
        wire.at_client().await;
        assert_eq!(wire.asked("a").await, None);
        wire.state("a", "running");
        wire.at_client().await;
        assert_eq!(wire.asked("a").await, None);
        wire.state("a", "idle");
        wire.at_client().await;
        wire.run("a").await;
        assert_eq!(wire.asked("a").await.as_deref(), Some("yes"));

        let params = json!({ "sessionId": "c", "cwd": "/", "replayFrom": { "type": "start" } });
        wire.client(json!({ "id": 4, "method": "session/resume", "params": params }));
        wire.at_agent().await;
        assert_eq!(wire.asked("c").await, None);
        wire.client(json!({ "id": 5, "method": "session/close", "params": { "sessionId": "a" } }));
        wire.at_agent().await;
        assert_eq!(wire.asked("a").await, None);
    });
}

#[test]
fn a_cancelled_turn_is_asked_for_also_if_the_prompt_comes_later() {
    smol::block_on(async {
        let mut wire = Wire::allowing().await;
        wire.update_seen("a", "subagent_update", json!({ "sessionId": "child" }))
            .await;
        assert_eq!(wire.asked("child").await.as_deref(), Some("yes"));
        wire.cancel("a");
        wire.at_agent().await;
        for session in ["a", "child"] {
            assert_eq!(wire.asked(session).await, None, "{session}");
        }
        // Another prompt before it has ended does not change that.
        wire.run("a").await;
        assert_eq!(wire.asked("a").await, None);
        wire.state("a", "idle");
        wire.at_client().await;
        wire.run("a").await;
        assert_eq!(wire.asked("a").await.as_deref(), Some("yes"));

        wire.cancel("b");
        wire.at_agent().await;
        wire.run("b").await;
        assert_eq!(wire.asked("b").await, None);
        wire.state("b", "idle");
        wire.at_client().await;
        wire.run("b").await;
        assert_eq!(wire.asked("b").await.as_deref(), Some("yes"));
    });
}

#[test]
fn a_prompt_needs_its_permit_and_so_do_all_its_subagents() {
    smol::block_on(async {
        let permits = Permits::default();
        let of_agent = permits.clone();
        let mut wire = Wire::set_up(json!([]), |setup| setup.permits = Some(of_agent)).await;
        wire.write_agents(json!([agent(json!({}))]));
        wire.run("a").await;
        assert_eq!(wire.asked("a").await, None);
        wire.state("a", "idle");
        wire.at_client().await;

        let permit = Arc::new(Permit::default());
        permits.give("a", Arc::clone(&permit));
        wire.run("a").await;
        assert!(permits.take("a").is_none());
        // Nobody knows whose it is.
        assert_eq!(wire.asked("one").await, None);
        let session = |id: &str| json!({ "type": "session", "sessionId": id });
        let update = json!({ "toolCallId": "s", "content": [session("one")] });
        wire.update_seen("a", "tool_call_update", update).await;
        let chunk = json!({ "toolCallId": "s", "content": session("two") });
        wire.update_seen("one", "tool_call_content_chunk", chunk)
            .await;
        for session in ["a", "one", "two"] {
            assert_eq!(wire.asked(session).await.as_deref(), Some("yes"));
        }
        assert_eq!(permit.allowed(), 3);
        // One of the client's own is no subagent, wherever it is shown.
        let update = json!({ "toolCallId": "s", "content": [session("b")] });
        wire.update_seen("a", "tool_call_update", update).await;
        assert_eq!(wire.asked("b").await, None);
        permit.ask();
        for session in ["a", "one", "two"] {
            assert_eq!(wire.asked(session).await, None, "{session}");
        }
        assert_eq!(permit.allowed(), 3);
    });
}

#[test]
fn what_a_call_is_has_to_be_known() {
    smol::block_on(async {
        let mut wire = Wire::allowing().await;
        let about = |call: &str| json!({ "type": "tool_call", "toolCall": { "toolCallId": call } });
        let command = json!({ "type": "command", "command": "x", "cwd": "/", "toolCallId": "t" });
        let plan = json!({
            "type": "tool_call", "toolCall": { "toolCallId": "plan", "kind": "switch_mode" },
        });
        // What was asked before is known, although it was refused.
        for subject in [about("t"), command.clone(), plan, about("plan")] {
            wire.ask_about("a", subject.clone());
            assert_eq!(wire.decided().await, None, "{subject}");
        }
        for (kind, expected) in [
            (json!("switch_mode"), None),
            (json!("_new"), None),
            (json!("edit"), Some("yes")),
            (Value::Null, None),
        ] {
            let update = json!({ "toolCallId": "t", "kind": kind });
            wire.update_seen("a", "tool_call_update", update).await;
            wire.ask_about("a", about("t"));
            assert_eq!(wire.decided().await.as_deref(), expected, "{kind}");
        }
        let update = json!({ "toolCallId": "t", "kind": "execute" });
        wire.update_seen("a", "tool_call_update", update).await;
        wire.ask_about("a", command);
        assert_eq!(wire.at_agent().await["id"], 7);
    });
}

#[test]
fn hooks_come_before_what_is_allowed() {
    smol::block_on(async {
        let other =
            r#"echo '{"result": {"outcome": {"outcome": "selected", "optionId": "always"}}}'"#;
        let run = |run: &str| json!({ "id": "h", "when": PERMISSION, "run": run, "wait": true });
        let mut late = run("sleep 60");
        late["timeout"] = json!(0.2);
        let wrong_filter =
            json!({ "id": "h", "when": ".message.x.y | test(\"a\")", "run": "exit 2" });
        let changes =
            json!({ "id": "h", "when": PERMISSION, "set": ".message | .params.title = \"x\"" });
        let off = json!({ "id": "h", "when": "lenght", "run": "x", "disabled": true });
        let mut wire = Wire::allowing().await;
        for (hook, expected) in [
            (run("exit 2"), Some("no")),
            (run(other), Some("always")),
            (run("exit 0"), Some("yes")),
            (off, Some("yes")),
            // What has failed could have been a no.
            (run("exit 1"), None),
            (run("no-such-command"), None),
            (run("echo '{\"decision\": \"perhaps\"}'"), None),
            (late, None),
            (wrong_filter, None),
            (changes, None),
            (
                json!({ "id": "h", "when": "lenght", "run": "exit 2" }),
                None,
            ),
        ] {
            wire.write(&json!([hook]).to_string());
            assert_eq!(wire.asked("a").await.as_deref(), expected, "{hook}");
        }
        wire.write("[{");
        assert_eq!(wire.asked("a").await, None);
    });
}

#[test]
fn what_a_hook_holds_belongs_to_the_turn_it_came_in() {
    smol::block_on(async {
        let wait = "until [ -e go ]; do sleep 0.02; done";
        let hook = json!({ "id": "h", "when": PERMISSION, "run": wait, "wait": true });
        let mut wire = Wire::allowing().await;
        wire.write(&json!([hook]).to_string());
        wire.ask_about("a", execute("t"));
        wire.state("a", "idle");
        wire.prompt(3, "a", "go");
        wire.at_agent().await;
        wire.agent(json!({ "id": 3, "result": { "messageId": "p" } }));
        std::fs::write(wire.path("go"), "").unwrap();
        assert_eq!(wire.decided().await, None);
    });
}

/// A relay that can be stopped between the decision and the answer.
struct Stepped {
    relay: Relay,
    folder: tempfile::TempDir,
    permits: Permits,
}

impl Stepped {
    /// With the sessions `a` and `b`.
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let file = json!({ "agents": [agent(json!({}))] }).to_string();
        std::fs::write(folder.path().join("agents.json"), file).unwrap();
        let permits = Permits::default();
        let mut setup = setup(folder.path());
        setup.permits = Some(permits.clone());
        let relay = Relay::new(setup);
        let mut stepped = Self {
            relay,
            folder,
            permits,
        };
        for (id, session) in [(1, "a"), (2, "b")] {
            let params = json!({ "cwd": "/" });
            stepped.client(json!({ "id": id, "method": "session/new", "params": params }));
            stepped.agent(json!({ "id": id, "result": { "sessionId": session } }));
        }
        stepped
    }

    fn take(&mut self, from: Side, mut message: Value) {
        message["jsonrpc"] = "2.0".into();
        let message = serde_json::from_value(message).unwrap();
        self.relay.take(from, TransportFrame::Single(message));
    }

    fn client(&mut self, message: Value) {
        self.take(Side::Client, message);
    }

    fn agent(&mut self, message: Value) {
        self.take(Side::Agent, message);
    }

    fn update(&mut self, session: &str, update: Value) {
        let params = json!({ "sessionId": session, "update": update });
        self.agent(json!({ "method": "session/update", "params": params }));
    }

    fn run(&mut self, session: &str, asks: bool) -> Arc<Permit> {
        let permit = Arc::new(Permit::new(asks));
        self.permits.give(session, Arc::clone(&permit));
        let params = json!({ "sessionId": session, "prompt": [] });
        self.client(json!({ "id": 3, "method": "session/prompt", "params": params }));
        self.update(
            session,
            json!({ "sessionUpdate": "state_update", "state": "running" }),
        );
        permit
    }

    fn tell_of(&mut self, session: &str, child: &str) {
        self.update(
            session,
            json!({ "sessionUpdate": "subagent_update", "sessionId": child }),
        );
    }

    /// Whether a request is allowed if this happens once all is decided but the answer.
    fn allows(&mut self, session: &str, meanwhile: impl FnOnce(&mut Self)) -> bool {
        self.relay.outbox.clear();
        let params = json!({ "sessionId": session, "subject": execute("t"), "options": [
            { "optionId": "yes", "kind": "allow_once" },
            { "optionId": "no", "kind": "reject_once" },
        ] });
        self.agent(json!({ "id": 7, "method": "session/request_permission", "params": params }));
        let decided: Vec<_> = self.relay.work.drain(..).map(smol::block_on).collect();
        meanwhile(self);
        decided.into_iter().for_each(|done| self.relay.go_on(done));
        let is_answer = |(to, frame): &(Side, TransportFrame)| {
            *to == Side::Agent
                && matches!(
                    frame,
                    TransportFrame::Single(RawJsonRpcMessage::Response(_))
                )
        };
        self.relay.outbox.iter().any(is_answer)
    }
}

#[test]
fn all_has_to_be_true_still_when_the_answer_is_given() {
    let mut it = Stepped::new();
    it.run("a", false);
    assert!(it.allows("a", |_| {}));
    let kind =
        json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t", "kind": "switch_mode" });
    assert!(!it.allows("a", |it| it.update("a", kind)));
    assert!(it.allows("a", |_| {}));
    let hook =
        json!([{ "id": "h", "when": "true", "run": "exit 2", "wait": true, "disabled": true }]);
    assert!(!it.allows("a", |it| {
        std::fs::write(it.folder.path().join("hooks.json"), hook.to_string()).unwrap();
    }));
    assert!(it.allows("a", |_| {}));
    let idle = json!({ "sessionUpdate": "state_update", "state": "idle" });
    assert!(!it.allows("a", |it| {
        it.update("a", idle);
        it.run("a", false);
    }));
}

#[test]
fn nothing_is_allowed_once_a_cancel_is_accepted() {
    let mut it = Stepped::new();
    let permit = it.run("a", false);
    // The relay has not heard of it.
    assert!(!it.allows("a", |_| permit.ask()));
    assert_eq!(permit.allowed(), 0);
}

#[test]
fn a_subagent_belongs_to_the_one_turn_that_has_told_of_it() {
    let idle = || json!({ "sessionUpdate": "state_update", "state": "idle" });
    let mut it = Stepped::new();
    it.run("a", false);
    it.tell_of("a", "child");
    it.tell_of("child", "grandchild");
    assert!(it.allows("child", |_| {}) && it.allows("grandchild", |_| {}));
    // In another turn it may still work for the one before.
    it.update("a", idle());
    it.run("a", false);
    assert!(!it.allows("child", |_| {}) && !it.allows("grandchild", |_| {}));
    it.tell_of("a", "child");
    assert!(it.allows("child", |_| {}));

    it.run("b", true);
    assert!(!it.allows("child", |it| it.tell_of("b", "child")));
    it.tell_of("a", "child");
    it.tell_of("child", "grandchild");
    assert!(!it.allows("child", |_| {}) && !it.allows("grandchild", |_| {}));
    assert!(it.allows("a", |_| {}));
}
