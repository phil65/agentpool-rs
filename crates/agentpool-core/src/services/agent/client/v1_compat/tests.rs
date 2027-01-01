use agent_client_protocol::v2::schema::{
    ContentBlock, InitializeResponse, RequestPermissionRequest, SessionUpdate, StateUpdate,
    StopReason, ToolCallContent, UpdateSessionNotification,
};

use super::*;

/// Both ends of an adapter, in JSON.
struct Wire {
    adapter: Adapter,
    to_client: Vec<Value>,
    to_agent: Vec<Value>,
}

impl Wire {
    fn new() -> Self {
        Self {
            adapter: Adapter::new(),
            to_client: Vec::new(),
            to_agent: Vec::new(),
        }
    }

    /// Connected to a v1 agent with these capabilities.
    fn v1(capabilities: Value) -> Self {
        let mut wire = Self::new();
        wire.initialize();
        wire.agent(json!({ "id": 0, "result": {
            "protocolVersion": 1, "agentCapabilities": capabilities,
        } }));
        wire.clear();
        wire
    }

    /// The same with the session `s` and these fields in the answer that opened it.
    fn with_session(capabilities: Value, mut opened: Value) -> Self {
        let mut wire = Self::v1(capabilities);
        opened["sessionId"] = json!("s");
        wire.client(json!({ "id": 1, "method": "session/new", "params": { "cwd": "/w" } }));
        wire.agent(json!({ "id": 1, "result": opened }));
        wire.clear();
        wire
    }

    fn initialize(&mut self) {
        self.client(json!({ "id": 0, "method": "initialize", "params": {
            "protocolVersion": 2,
            "info": { "name": "test", "version": "1" },
            "capabilities": { "auth": { "terminal": {} }, "elicitation": { "form": {} } },
        } }));
    }

    fn clear(&mut self) {
        self.to_client.clear();
        self.to_agent.clear();
    }

    fn send(&mut self, from: Side, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        let message = serde_json::from_value(message).unwrap();
        for (to, message) in self.adapter.handle(from, message) {
            let mut message = serde_json::to_value(message).unwrap();
            message.as_object_mut().unwrap().remove("jsonrpc");
            match to {
                Side::Client => self.to_client.push(message),
                Side::Agent => self.to_agent.push(message),
            }
        }
    }

    fn client(&mut self, message: Value) {
        self.send(Side::Client, message);
    }

    fn agent(&mut self, message: Value) {
        self.send(Side::Agent, message);
    }

    fn prompt(&mut self, id: u64, text: &str) {
        self.client(json!({ "id": id, "method": "session/prompt", "params": {
            "sessionId": "s", "prompt": [{ "type": "text", "text": text }],
            "idempotencyKey": format!("key-{text}"),
        } }));
    }

    fn cancel(&mut self) {
        self.client(json!({ "method": "session/cancel", "params": { "sessionId": "s" } }));
    }

    fn update(&mut self, update: Value) {
        self.agent(json!({ "method": "session/update", "params": {
            "sessionId": "s", "update": update,
        } }));
    }

    fn ask_permission(&mut self, id: u64) {
        self.agent(
            json!({ "id": id, "method": "session/request_permission", "params": {
                "sessionId": "s",
                "toolCall": { "toolCallId": "call", "title": "Write a.txt", "status": null },
                "options": [{ "optionId": "yes", "name": "Yes", "kind": "allow_once" }],
            } }),
        );
    }

    /// The updates the client got, read as v2.
    fn updates(&self) -> Vec<SessionUpdate> {
        let updates = self.to_client.iter();
        updates
            .filter(|message| message["method"] == "session/update")
            .map(|message| {
                let params = message["params"].clone();
                let update: UpdateSessionNotification = serde_json::from_value(params).unwrap();
                assert!(
                    !matches!(update.update, SessionUpdate::Other(_)),
                    "{message}"
                );
                update.update
            })
            .collect()
    }

    fn raw_updates(&self) -> Vec<&Value> {
        let updates = self.to_client.iter();
        updates
            .filter(|message| message["method"] == "session/update")
            .map(|message| &message["params"]["update"])
            .collect()
    }

    fn answer(&self, id: u64) -> &Value {
        let mut answers = self.to_client.iter();
        answers
            .find(|message| message["id"] == id && message.get("method").is_none())
            .unwrap_or_else(|| panic!("no answer to {id}: {:#?}", self.to_client))
    }
}

fn say(text: &str) -> Value {
    json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } })
}

#[test]
fn initialize_speaks_both_versions_and_reads_v1() {
    let mut wire = Wire::new();
    wire.initialize();
    let sent = &wire.to_agent[0]["params"];
    assert_eq!(sent["protocolVersion"], 2);
    assert_eq!(sent["info"], sent["clientInfo"]);
    let capabilities = &sent["clientCapabilities"];
    assert_eq!(
        capabilities["fs"],
        json!({ "readTextFile": false, "writeTextFile": false })
    );
    assert_eq!(capabilities["terminal"], false);
    assert_eq!(capabilities["auth"], json!({ "terminal": true }));

    // Version 2 only repeated: the rest is v1.
    wire.agent(json!({ "id": 0, "result": {
        "protocolVersion": 2,
        "agentInfo": { "name": "old", "version": "3" },
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": { "image": true, "audio": false },
            "mcpCapabilities": { "http": true },
            "sessionCapabilities": { "fork": {}, "delete": null },
            "auth": { "status": {} },
        },
        "authMethods": [
            { "id": "web", "name": "Web" },
            { "id": "tty", "name": "Tty", "type": "terminal", "args": ["login"], "env": { "A": "1" } },
        ],
    } }));
    let result = wire.answer(0)["result"].clone();
    assert_eq!(
        result["authMethods"],
        json!([
            { "methodId": "web", "name": "Web", "type": "agent" },
            {
                "methodId": "tty", "name": "Tty", "type": "terminal", "args": ["login"],
                "env": [{ "name": "A", "value": "1" }],
            },
        ])
    );
    let result: InitializeResponse = serde_json::from_value(result).unwrap();
    assert_eq!(result.info.name, "old");
    assert!(result.capabilities.auth.unwrap().status.is_some());
    let session = result.capabilities.session.unwrap();
    assert!(session.fork.is_some() && session.options.is_some() && session.delete.is_none());
    let (prompt, mcp) = (session.prompt.unwrap(), session.mcp.unwrap());
    assert!(prompt.image.is_some() && prompt.audio.is_none());
    assert!(mcp.stdio.is_some() && mcp.http.is_some() && mcp.acp.is_none());
}

#[test]
fn a_v2_agent_is_left_alone() {
    let mut wire = Wire::new();
    wire.initialize();
    wire.agent(json!({ "id": 0, "error": { "code": -32602, "message": "unknown field" } }));
    assert!(wire.to_client.is_empty());
    let again = &wire.to_agent[1]["params"];
    assert!(again.get("clientCapabilities").is_none() && again["info"]["name"] == "test");

    let result = json!({
        "protocolVersion": 2, "info": { "name": "new", "version": "1" },
        "capabilities": { "session": {} }, "agentCapabilities": { "loadSession": true },
    });
    wire.agent(json!({ "id": 0, "result": result }));
    assert_eq!(wire.answer(0)["result"], result);
    wire.clear();

    let from_client = [
        json!({ "id": 1, "method": "session/new", "params": {
            "cwd": "/w", "mcpServers": [{ "type": "stdio", "name": "m", "command": "m" }],
        } }),
        json!({ "id": 2, "method": "session/prompt", "params": {
            "sessionId": "s", "prompt": [], "idempotencyKey": "k",
        } }),
        json!({ "method": "session/cancel", "params": { "sessionId": "s" } }),
        json!({ "id": 7, "error": { "code": -32800, "message": "cancelled" } }),
    ];
    let from_agent = [
        json!({ "id": 2, "result": { "messageId": "m" } }),
        json!({ "method": "session/update", "params": { "sessionId": "s", "update": {
            "sessionUpdate": "tool_call_update", "toolCallId": "c", "title": null,
        } } }),
        json!({ "id": 7, "method": "session/request_permission", "params": { "sessionId": "s" } }),
        json!({ "method": "$/cancel_request", "params": { "requestId": 7 } }),
    ];
    for message in &from_client {
        wire.client(message.clone());
    }
    for message in &from_agent {
        wire.agent(message.clone());
    }
    assert_eq!(wire.to_agent, from_client);
    assert_eq!(wire.to_client, from_agent);
}

#[test]
fn a_turn_has_v2s_order_and_ids() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "hi");
    assert_eq!(
        wire.to_agent[0]["params"],
        json!({ "sessionId": "s", "prompt": [{ "type": "text", "text": "hi" }] })
    );
    let message = wire.answer(2)["result"]["messageId"].clone();
    assert_eq!(wire.to_client[0]["id"], 2, "accepted first");
    // Some agents repeat the prompt.
    wire.update(json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "hi" } }));
    wire.update(say("a"));
    wire.update(say("b"));
    wire.update(json!({
        "sessionUpdate": "tool_call", "toolCallId": "1", "title": "Edit", "rawInput": null,
        "content": [{ "type": "diff", "path": "/w/a", "oldText": "x\ny\n", "newText": "x\nz\n" }],
    }));
    wire.update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "1", "status": "completed", "title": null }));
    wire.update(say("c"));
    wire.update(json!({ "sessionUpdate": "plan", "entries": [
        { "content": "do", "priority": "high", "status": "pending" },
    ] }));
    wire.agent(json!({ "id": 2, "result": {
        "stopReason": "end_turn", "usage": { "inputTokens": 3, "outputTokens": 4 },
    } }));

    let updates = wire.updates();
    let [
        SessionUpdate::UserMessage(user),
        SessionUpdate::StateUpdate(StateUpdate::Running(_)),
        SessionUpdate::AgentMessageChunk(a),
        SessionUpdate::AgentMessageChunk(b),
        SessionUpdate::ToolCallUpdate(started),
        SessionUpdate::ToolCallUpdate(done),
        SessionUpdate::AgentMessageChunk(c),
        SessionUpdate::PlanUpdate(_),
        SessionUpdate::TokenUsage(usage),
        SessionUpdate::StateUpdate(StateUpdate::Idle(idle)),
    ] = updates.as_slice()
    else {
        panic!("{updates:#?}");
    };
    assert_eq!(json!(user.message_id), message);
    assert_eq!(a.message_id, b.message_id);
    assert_ne!(a.message_id, c.message_id);
    assert!(matches!(&c.content, ContentBlock::Text(text) if text.text == "c"));
    assert_eq!(started.tool_call_id, done.tool_call_id);
    assert!(done.title.is_undefined(), "null is no change in v1");
    let Some([ToolCallContent::Diff(diff)]) = started.content.value().map(Vec::as_slice) else {
        panic!("{started:?}");
    };
    assert_eq!(
        diff.patch.as_ref().unwrap().text,
        "diff --git /w/a /w/a\n--- /w/a\n+++ /w/a\n@@ -1,2 +1,2 @@\n x\n-y\n+z\n"
    );
    assert_eq!(usage.usage.total_tokens, 7);
    assert_eq!(idle.stop_reason, Some(StopReason::EndTurn));

    // An update after the end still belongs to that turn.
    wire.clear();
    wire.update(say("late"));
    assert_eq!(wire.raw_updates().len(), 1);
}

#[test]
fn ids_an_agent_uses_again_in_a_later_turn_are_new_ones() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    let mut seen = Vec::new();
    for prompt in [2, 3] {
        wire.prompt(prompt, &format!("prompt {prompt}"));
        wire.clear();
        let mut chunk = say("a");
        chunk["messageId"] = json!("m");
        wire.update(chunk.clone());
        wire.update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c", "title": "T" }));
        wire.update(
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c", "status": "failed" }),
        );
        wire.update(chunk);
        let updates = wire.raw_updates();
        assert_eq!(updates[0]["messageId"], updates[3]["messageId"]);
        assert_eq!(updates[1]["toolCallId"], updates[2]["toolCallId"]);
        seen.push((
            updates[0]["messageId"].clone(),
            updates[1]["toolCallId"].clone(),
        ));
        wire.agent(json!({ "id": prompt, "result": { "stopReason": "end_turn" } }));
    }
    assert_eq!(seen[0], (json!("m"), json!("c")));
    assert!(seen[0].0 != seen[1].0 && seen[0].1 != seen[1].1);
}

#[test]
fn a_failed_prompt_ends_the_turn_with_the_error() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "hi");
    wire.update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c", "title": "T" }));
    wire.clear();
    wire.agent(json!({ "id": 2, "error": {
        "code": -32603, "message": "Internal error", "data": { "details": "no quota" },
    } }));
    assert_eq!(wire.raw_updates()[0]["status"], "cancelled");
    assert_eq!(
        *wire.raw_updates()[1],
        json!({
            "sessionUpdate": "state_update", "state": "idle", "stopReason": "error",
            "error": { "code": -32603, "message": "Internal error: no quota" },
        })
    );
    assert_eq!(wire.to_client.len(), 2, "the prompt was answered before");
}

#[test]
fn cancel_answers_open_questions_and_ends_as_cancelled() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "hi");
    wire.prompt(3, "later");
    wire.ask_permission(70);
    let asked = wire.to_client.last().unwrap()["params"].clone();
    let asked: RequestPermissionRequest = serde_json::from_value(asked).unwrap();
    assert_eq!(asked.title, "Write a.txt");
    assert!(asked.subject.is_some());
    wire.clear();

    wire.cancel();
    assert_eq!(wire.answer(3)["error"]["code"], -32800);
    assert_eq!(wire.to_client[1]["method"], "$/cancel_request");
    assert_eq!(wire.to_client[1]["params"]["requestId"], 70);
    let refused = json!({ "outcome": { "outcome": "cancelled" } });
    assert_eq!(wire.to_agent[0]["method"], "session/cancel");
    assert_eq!(wire.to_agent[1], json!({ "id": 70, "result": refused }));

    // The client's own answer comes too late, and so does the agent's next question.
    wire.clear();
    wire.client(json!({ "id": 70, "error": { "code": -32800, "message": "cancelled" } }));
    assert!(wire.to_agent.is_empty());
    wire.ask_permission(71);
    assert_eq!(wire.to_agent[0], json!({ "id": 71, "result": refused }));
    assert!(wire.to_client.is_empty());

    wire.agent(json!({ "id": 2, "error": { "code": -32603, "message": "aborted" } }));
    assert_eq!(wire.raw_updates()[0]["status"], "cancelled");
    assert_eq!(wire.raw_updates()[1]["stopReason"], "cancelled");

    // There is no turn to cancel any more.
    wire.clear();
    wire.cancel();
    assert!(wire.to_agent.is_empty() && wire.to_client.is_empty());
}

#[test]
fn a_question_still_open_at_the_end_is_withdrawn_and_the_next_prompt_starts() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "hi");
    wire.agent(
        json!({ "id": 70, "method": "elicitation/create", "params": {
            "requestId": 2, "mode": "form", "message": "Which?",
        } }),
    );
    assert_eq!(wire.to_client.last().unwrap()["params"]["sessionId"], "s");
    wire.prompt(3, "next");
    assert_eq!(wire.to_agent.len(), 1, "v1 has one turn at a time");
    wire.clear();
    wire.agent(json!({ "id": 2, "result": { "stopReason": "end_turn" } }));
    assert_eq!(
        wire.to_agent[0],
        json!({ "id": 70, "result": { "action": "cancel" } })
    );
    assert_eq!(wire.to_client[0]["method"], "$/cancel_request");
    assert_eq!(wire.raw_updates()[0]["state"], "idle");
    assert!(wire.answer(3)["result"]["messageId"].is_string());
    assert_eq!(wire.to_agent[1]["id"], 3);
}

#[test]
fn an_answered_permission_reaches_the_agent() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "hi");
    wire.ask_permission(70);
    wire.clear();
    let answer = json!({ "id": 70, "result": {
        "outcome": { "outcome": "selected", "optionId": "yes" },
    } });
    wire.client(answer.clone());
    assert_eq!(wire.to_agent, [answer]);
    wire.agent(json!({ "id": 2, "result": { "stopReason": "end_turn" } }));
    assert_eq!(wire.to_agent.len(), 1);
}

fn models_and_modes() -> Value {
    json!({
        "configOptions": [{
            "id": "effort", "name": "Effort", "type": "select", "currentValue": "low",
            "options": [{ "group": "g", "name": "G", "options": [
                { "value": "low", "name": "Low" }, { "value": "high", "name": "High" },
            ] }],
        }],
        "models": { "currentModelId": "a", "availableModels": [
            { "modelId": "a", "name": "A" }, { "modelId": "b", "name": "B", "description": "big" },
        ] },
        "modes": { "currentModeId": "ask", "availableModes": [
            { "id": "ask", "name": "Ask" }, { "id": "code", "name": "Code" },
        ] },
    })
}

/// The options' IDs and current values.
fn current(options: &Value) -> Vec<(&str, &str)> {
    let options = options.as_array().unwrap().iter();
    options
        .map(|option| {
            let text = |name: &str| option[name].as_str().unwrap();
            (text("configId"), text("currentValue"))
        })
        .collect()
}

#[test]
fn models_and_modes_are_options() {
    let mut wire = Wire::with_session(json!({}), models_and_modes());
    let set = |id: u64, option: &str, value: &str| {
        json!({ "id": id, "method": "session/set_config_option", "params": {
            "sessionId": "s", "configId": option, "type": "id", "value": value,
        } })
    };
    wire.client(set(2, "model", "b"));
    wire.client(set(3, "mode", "code"));
    wire.client(set(4, "effort", "high"));
    assert_eq!(
        wire.to_agent,
        [
            json!({ "id": 2, "method": "session/set_model", "params": {
                "sessionId": "s", "modelId": "b",
            } }),
            json!({ "id": 3, "method": "session/set_mode", "params": {
                "sessionId": "s", "modeId": "code",
            } }),
            json!({ "id": 4, "method": "session/set_config_option", "params": {
                "sessionId": "s", "configId": "effort", "value": "high",
            } }),
        ]
    );
    wire.agent(json!({ "id": 2, "result": {} }));
    let options = &wire.answer(2)["result"]["configOptions"];
    assert_eq!(options[0]["options"][0]["groupId"], "g");
    assert_eq!(
        current(options),
        [("effort", "low"), ("model", "b"), ("mode", "ask")]
    );

    // A failure changes nothing, and the agent can switch by itself.
    wire.agent(json!({ "id": 3, "error": { "code": -32603, "message": "no" } }));
    assert_eq!(wire.answer(3)["error"]["message"], "no");
    wire.update(json!({ "sessionUpdate": "current_mode_update", "currentModeId": "code" }));
    let options = &wire.raw_updates()[0]["configOptions"];
    assert_eq!(
        current(options),
        [("effort", "low"), ("model", "b"), ("mode", "code")]
    );
    // Once the agent lists its mode as an option, ours is gone.
    wire.update(
        json!({ "sessionUpdate": "config_option_update", "configOptions": [
        { "id": "m", "category": "mode", "name": "M", "type": "select", "currentValue": "x",
          "options": [] },
    ] }),
    );
    let options = &wire.raw_updates()[1]["configOptions"];
    assert_eq!(current(options), [("m", "x"), ("model", "b")]);
}

#[test]
fn initial_options_are_set_before_the_client_hears_of_the_session() {
    let mut wire = Wire::v1(json!({}));
    wire.client(json!({ "id": 1, "method": "session/new", "params": {
        "cwd": "/w",
        "mcpServers": [{ "type": "stdio", "name": "m", "command": "/m" }],
        "configOptions": [
            { "configId": "nonsense", "type": "id", "value": "x" },
            { "configId": "model", "type": "id", "value": "a" },
            { "configId": "effort", "type": "id", "value": "high" },
            { "configId": "mode", "type": "id", "value": "code" },
        ],
    } }));
    assert_eq!(
        wire.to_agent[0]["params"],
        json!({
            "cwd": "/w",
            "mcpServers": [{ "name": "m", "command": "/m", "args": [], "env": [] }],
        })
    );
    // Before the answer, the client could not place this.
    wire.update(
        json!({ "sessionUpdate": "available_commands_update", "availableCommands": [
        { "name": "plan", "description": "d", "input": { "hint": "what" } },
    ] }),
    );
    let mut opened = models_and_modes();
    opened["sessionId"] = json!("s");
    wire.agent(json!({ "id": 1, "result": opened }));
    assert_eq!(wire.to_agent[1]["params"]["configId"], "effort");
    wire.agent(json!({ "id": wire.to_agent[1]["id"], "error": { "code": 1, "message": "no" } }));
    assert_eq!(wire.to_agent[2]["params"]["modeId"], "code");
    assert!(wire.to_client.is_empty());
    wire.update(json!({ "sessionUpdate": "current_mode_update", "currentModeId": "code" }));
    wire.agent(json!({ "id": wire.to_agent[2]["id"], "result": {} }));

    let result = &wire.to_client[0]["result"];
    assert_eq!(result["sessionId"], "s");
    assert_eq!(
        current(&result["configOptions"]),
        [("effort", "low"), ("model", "a"), ("mode", "code")]
    );
    assert_eq!(wire.to_client.len(), 2);
    assert_eq!(
        wire.raw_updates()[0]["availableCommands"][0],
        json!({
            "type": "command", "name": "plan", "description": "d",
            "input": { "type": "text", "hint": "what" },
        })
    );
}

#[test]
fn options_without_a_session_come_from_one_that_is_removed_again() {
    let mut wire = Wire::v1(json!({ "sessionCapabilities": { "close": {}, "delete": {} } }));
    wire.client(json!({ "id": 1, "method": "session/options", "params": { "cwd": "/w" } }));
    let probe = wire.to_agent[0].clone();
    assert_eq!(probe["method"], "session/new");
    assert_eq!(probe["params"], json!({ "cwd": "/w", "mcpServers": [] }));
    let mut opened = models_and_modes();
    opened["sessionId"] = json!("s");
    wire.agent(json!({ "id": probe["id"], "result": opened }));
    assert_eq!(
        current(&wire.answer(1)["result"]["configOptions"]),
        [("effort", "low"), ("model", "a"), ("mode", "ask")]
    );
    let methods = [1, 2].map(|index| wire.to_agent[index]["method"].as_str().unwrap());
    assert_eq!(methods, ["session/close", "session/delete"]);

    // Nothing else of it reaches the client.
    wire.clear();
    wire.update(json!({ "sessionUpdate": "available_commands_update", "availableCommands": [] }));
    wire.ask_permission(70);
    assert!(wire.to_client.is_empty());
    assert_eq!(
        wire.to_agent[0]["result"]["outcome"]["outcome"],
        "cancelled"
    );

    wire.client(json!({ "id": 2, "method": "session/options", "params": { "cwd": "/w" } }));
    let error = json!({ "code": -32000, "message": "Log in first" });
    let probe = wire.to_agent[1]["id"].clone();
    wire.agent(json!({ "id": probe, "error": error }));
    assert_eq!(wire.answer(2)["error"], error);
}

#[test]
fn earlier_sessions_are_loaded_or_resumed() {
    let resume = |replay: Value| {
        json!({ "id": 1, "method": "session/resume", "params": {
            "sessionId": "s", "cwd": "/w", "replayFrom": replay,
        } })
    };
    let start = json!({ "type": "start" });

    let mut wire =
        Wire::v1(json!({ "loadSession": true, "sessionCapabilities": { "resume": {} } }));
    wire.client(resume(start.clone()));
    assert_eq!(wire.to_agent[0]["method"], "session/load");
    assert!(wire.to_agent[0]["params"].get("replayFrom").is_none());
    let user = |text: &str| json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": text } });
    for update in [user("a"), user("b"), say("c"), user("d")] {
        wire.update(update);
    }
    wire.agent(json!({ "id": 1, "result": null }));
    let updates = wire.raw_updates();
    assert_eq!(updates[0]["messageId"], updates[1]["messageId"]);
    assert_ne!(updates[0]["messageId"], updates[3]["messageId"]);
    assert_eq!(updates[4]["sessionUpdate"], "replay_complete");
    assert_eq!(updates[5]["state"], "idle");
    let answer = json!({ "id": 1, "result": { "configOptions": [] } });
    assert_eq!(*wire.to_client.last().unwrap(), answer);

    wire.client(resume(Value::Null));
    assert_eq!(wire.to_agent[1]["method"], "session/resume");
    wire.clear();
    wire.agent(json!({ "id": 1, "result": {} }));
    assert_eq!(wire.raw_updates()[0]["state"], "idle");
    wire.clear();
    wire.client(resume(json!({ "type": "cursor" })));
    assert_eq!(wire.answer(1)["error"]["code"], -32602);

    let mut wire = Wire::v1(json!({ "sessionCapabilities": { "resume": {} } }));
    wire.client(resume(start.clone()));
    wire.agent(json!({ "id": 1, "result": {} }));
    let updates = wire.updates();
    assert!(matches!(updates[0], SessionUpdate::Notice(_)));
    assert!(matches!(updates[1], SessionUpdate::ReplayComplete(_)));

    let mut wire = Wire::v1(json!({}));
    wire.client(resume(start));
    assert_eq!(wire.answer(1)["error"]["code"], -32601);
}

#[test]
fn a_past_nobody_asked_for_stays_here() {
    let mut wire = Wire::v1(json!({ "loadSession": true }));
    let params = json!({ "sessionId": "s", "cwd": "/w" });
    wire.client(json!({ "id": 1, "method": "session/resume", "params": params }));
    assert_eq!(wire.to_agent[0]["method"], "session/load");
    wire.update(say("old"));
    wire.update(json!({ "sessionUpdate": "available_commands_update", "availableCommands": [] }));
    wire.agent(json!({ "id": 1, "result": {} }));
    wire.update(say("new"));
    let updates = wire.raw_updates();
    assert_eq!(updates.len(), 3, "{updates:?}");
    assert_eq!(updates[0]["sessionUpdate"], "available_commands_update");
    assert_eq!(updates[1]["state"], "idle");
    assert_eq!(updates[2]["content"]["text"], "new");
}

#[test]
fn a_replay_is_not_held_up_by_another_session() {
    let mut wire = Wire::v1(json!({ "loadSession": true }));
    wire.client(json!({ "id": 1, "method": "session/new", "params": { "cwd": "/w" } }));
    wire.client(json!({ "id": 2, "method": "session/resume", "params": {
        "sessionId": "s", "cwd": "/w", "replayFrom": { "type": "start" },
    } }));
    wire.update(say("old"));
    wire.agent(json!({ "id": 2, "result": {} }));
    let updates = wire.raw_updates();
    assert_eq!(updates[0]["content"]["text"], "old");
    assert_eq!(updates[1]["sessionUpdate"], "replay_complete");
}

#[test]
fn a_session_made_for_its_options_can_be_opened() {
    let mut wire = Wire::v1(json!({ "sessionCapabilities": { "resume": {} } }));
    wire.client(json!({ "id": 1, "method": "session/options", "params": { "cwd": "/w" } }));
    let probe = wire.to_agent[0]["id"].clone();
    wire.agent(json!({ "id": probe, "result": { "sessionId": "s" } }));
    let params = json!({ "sessionId": "s", "cwd": "/w" });
    wire.client(json!({ "id": 2, "method": "session/resume", "params": params }));
    wire.agent(json!({ "id": 2, "result": {} }));
    wire.prompt(3, "a");
    wire.clear();
    wire.update(say("b"));
    wire.ask_permission(70);
    assert_eq!(wire.raw_updates()[0]["content"]["text"], "b");
    assert_eq!(wire.to_client[1]["method"], "session/request_permission");
    assert!(wire.to_agent.is_empty());
}

#[test]
fn a_prompt_for_the_running_turn_is_repeated_like_any_other() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "a");
    let steer = |wire: &mut Wire, id: u64, outcome: &str| {
        wire.clear();
        let content = json!([{ "type": "text", "text": "b" }]);
        wire.client(json!({ "id": id, "method": "_session/steering", "params": {
            "sessionId": "s", "prompt": content,
        } }));
        assert_eq!(wire.to_agent[0]["method"], "_session/steering");
        wire.agent(json!({ "id": id, "result": { "outcome": outcome } }));
        assert_eq!(wire.answer(id)["result"]["outcome"], outcome);
        wire.updates()
    };
    let updates = steer(&mut wire, 3, "injected");
    assert!(
        matches!(&updates[..], [SessionUpdate::UserMessage(_)]),
        "{updates:?}"
    );
    assert!(steer(&mut wire, 4, "promptRequired").is_empty());
}

#[test]
fn a_prompt_that_comes_again_does_not_run_again() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "a");
    let message = wire.answer(2)["result"]["messageId"].clone();
    wire.prompt(3, "b");
    // One during the turn, one that waits behind it, and one after the end.
    wire.prompt(4, "a");
    wire.prompt(5, "b");
    wire.agent(json!({ "id": 2, "result": { "stopReason": "end_turn" } }));
    wire.agent(json!({ "id": 3, "result": { "stopReason": "end_turn" } }));
    wire.prompt(6, "a");
    for id in [4, 6] {
        assert_eq!(wire.answer(id)["result"]["messageId"], message);
    }
    assert_eq!(
        wire.answer(5)["result"]["messageId"],
        wire.answer(3)["result"]["messageId"]
    );
    let sent: Vec<_> = wire.to_agent.iter().map(|sent| &sent["id"]).collect();
    assert_eq!(sent, [2, 3]);
}

#[test]
fn what_the_agent_says_after_the_client_left_ends_the_translation() {
    let (client, for_client) = Channel::duplex();
    let (for_agent, agent) = Channel::duplex();
    let translation = std::thread::spawn(|| smol::block_on(translate(for_client, for_agent, None)));
    drop(client);
    std::thread::sleep(std::time::Duration::from_millis(50));
    let last = RawJsonRpcMessage::notification("session/update".to_owned(), json!({})).unwrap();
    let _ = agent.tx.unbounded_send(TransportFrame::Single(last));
    drop(agent);
    let start = std::time::Instant::now();
    while !translation.is_finished() {
        assert!(start.elapsed().as_secs() < 10, "it never ends");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn what_v1_does_not_have_is_refused() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    for (id, method) in [
        "session/list",
        "session/rewind",
        "quota/status",
        "auth/logout",
    ]
    .into_iter()
    .enumerate()
    {
        let id = id as u64 + 10;
        wire.client(json!({ "id": id, "method": method, "params": { "sessionId": "s" } }));
        let error = &wire.answer(id)["error"];
        assert_eq!(error["code"], -32601);
        assert!(error["message"].as_str().unwrap().contains(method));
    }
    wire.client(json!({ "id": 20, "method": "session/prompt", "params": {
        "sessionId": "s", "prompt": [{ "type": "skill", "name": "x" }],
    } }));
    assert_eq!(wire.answer(20)["error"]["code"], -32602);
    assert!(wire.to_agent.is_empty());

    wire.agent(json!({ "id": 5, "method": "fs/read_text_file", "params": { "sessionId": "s" } }));
    assert_eq!(wire.to_agent[0]["error"]["code"], -32601);

    wire.clear();
    wire.client(json!({ "id": 21, "method": "auth/login", "params": { "methodId": "web" } }));
    assert_eq!(wire.to_agent[0]["method"], "authenticate");
}

#[test]
fn closing_without_the_method_cancels_the_turn() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "hi");
    wire.clear();
    wire.client(json!({ "id": 3, "method": "session/close", "params": { "sessionId": "s" } }));
    assert_eq!(wire.to_agent[0]["method"], "session/cancel");
    assert_eq!(wire.answer(3)["result"], json!({}));
    wire.agent(json!({ "id": 2, "result": { "stopReason": "cancelled" } }));
    assert_eq!(wire.to_client.len(), 1);
}

#[test]
fn cancelling_reaches_a_subagents_question() {
    let mut wire = Wire::with_session(json!({}), json!({}));
    wire.prompt(2, "hi");
    wire.update(json!({ "sessionUpdate": "subagent_update", "sessionId": "child" }));
    wire.agent(
        json!({ "id": 70, "method": "session/request_permission", "params": {
            "sessionId": "child", "toolCall": { "toolCallId": "c" }, "options": [],
        } }),
    );
    wire.clear();
    wire.cancel();
    assert_eq!(wire.to_agent[1]["id"], 70);
    assert_eq!(wire.to_client[0]["method"], "$/cancel_request");
}

#[test]
fn diffs_become_git_patches() {
    let patch = |old: Option<&str>, new: &str| {
        let mut call = object(json!({ "content": [
            { "type": "diff", "path": "/f", "oldText": old, "newText": new },
        ] }));
        translate::tool_call(&mut call);
        let text = call["content"][0]["patch"]["text"].as_str();
        text.map(|text| text.split_once('\n').unwrap().1.to_owned())
    };
    assert_eq!(
        patch(None, "a\nb").unwrap(),
        "new file mode 100644\n--- /dev/null\n+++ /f\n@@ -0,0 +1,2 @@\n+a\n+b\n\\ No newline at end of file\n"
    );
    assert_eq!(
        patch(
            Some("1\n2\n3\n4\n5\n6\n7\n8\n9\n"),
            "1\n2\n3\n4\n6\n7\n8\n9\n"
        )
        .unwrap(),
        "--- /f\n+++ /f\n@@ -2,7 +2,6 @@\n 2\n 3\n 4\n-5\n 6\n 7\n 8\n"
    );
    assert_eq!(
        patch(Some("a\n"), "").unwrap(),
        "--- /f\n+++ /f\n@@ -1,1 +0,0 @@\n-a\n"
    );
    assert_eq!(
        patch(Some("a"), "a\n").unwrap(),
        "--- /f\n+++ /f\n@@ -1,1 +1,1 @@\n-a\n\\ No newline at end of file\n+a\n"
    );
    assert_eq!(patch(Some("a\n"), "a\n"), None);
}
