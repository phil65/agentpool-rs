//! A small ACP v2 agent for the tests: line-delimited JSON-RPC on stdio, no model.
//!
//! The prompt says what it does: `permission` asks for one, `hang` waits to be cancelled,
//! `fail` ends with an error, `short` is over before it was told that it runs, `form` asks
//! something that belongs to no session, `files` tells what is attached, `meta` the `_meta` its
//! session was opened with, `pid` its process, `crash` ends it, `careful` has it change its own mode,
//! `where` tells its folder, `edit` changes `a.txt` and makes `new.txt` there, `commit` also commits
//! that, `edit and hang` does not end after it, `answer` hands in the lines after it and `tool` tells of
//! the tool for that (see `tool`), `answer later` does it with the next prompt, `ask to answer` asks for
//! permission first as Claude Code does, `call` makes a tool call, `ask like it` does so for a command, `plan` for
//! a plan, `child asks` has a subagent ask, `other fails` is `fail` for that kind of agent and
//! `others fail` for all but that (`act and others fail` after a tool call, `edit and others crash`), anything else is echoed with
//! the session's options.
//!
//! `media` says the words after it, of which `png`, `wav`, `svg` and `junk` are pictures and sound with a
//! wrong type, `png:4000000` one of so many bytes. What is in a second line is handed in with the next prompt.
//! `shots 12` has a tool return so many pictures, reads another one, has a subagent make one, and shows the last.
//!
//! `use` tells what two calls of a model have used, and at the end the cost; `use and hang` only the first one.
//!
//! How many prompts a session had is kept in a file of the user's, under the session's folder, so that
//! another process can go on with it. It keeps neither the options nor the `_meta`.
//!
//! As its argument says, it has `many` models, has used 10 % more each time it is asked for the
//! `quota` and does not tell any more after 40 %, or learns that only `in-session`, or takes MCP
//! servers only `over-acp`, is `slow` to open a session again and to set an option,
//! tells its options only in a session that is opened `early`, is the `other` one, with models of another maker,
//! or is Antigravity (`acp`), which tells its quota only to who runs it with `-p /usage`,
//! or, as `claude` in v2, takes any prompt into a running turn and does not tell so (the others have the
//! extension for it): of a turn that hangs, `wrap up` is the end. `too late` and `barely late` come after it,
//! and the end is told before or after they are taken,
//! `permission` asks for one in a turn that hangs, which goes on,
//! or `queues`, as it takes no prompt into a running turn,
//! or hands in an answer whenever there is a tool for it, `says-yes` or, at first, `says-no`.

mod tool;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

struct Session {
    model: String,
    mode: String,
    prompts: usize,
    meta: Value,
    folder: PathBuf,
    server: Value,
    /// What it hands in with the next prompt.
    later: Option<String>,
}

fn send(message: &Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

fn update(session: &str, update: Value) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session, "update": update },
    }));
}

fn say(session: &str, prompt: usize, text: &str) {
    update(
        session,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": format!("answer-{prompt}"),
            "content": { "type": "text", "text": text },
        }),
    );
}

/// A tool call that returns a picture of so many bytes, told twice as real agents do.
fn shoot(session: &str, call: &str, kind: &str, size: usize) {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(size, 0);
    let data = BASE64.encode(bytes);
    let content = json!([{
        "type": "content",
        "content": { "type": "image", "mimeType": "image/png", "data": data },
    }]);
    for _ in 0..2 {
        update(
            session,
            json!({
                "sessionUpdate": "tool_call_update", "toolCallId": call, "kind": kind,
                "title": format!("Shot\n../../{call}"), "status": "completed", "content": content,
                "rawOutput": { "result": data },
            }),
        );
    }
}

/// One of the words after `media`.
fn say_word(session: &str, prompt: usize, word: &str) {
    let (kind, size) = word.split_once(':').unwrap_or((word, "0"));
    let mut bytes = match kind {
        "png" => b"\x89PNG\r\n\x1a\n".to_vec(),
        "wav" => b"RIFF\0\0\0\0WAVEfmt ".to_vec(),
        "svg" => b"<svg/>".to_vec(),
        "junk" => b"junk".to_vec(),
        text => return say(session, prompt, &format!("{text} ")),
    };
    bytes.resize(bytes.len().max(size.parse().unwrap()), 0);
    let content = json!({
        "type": if kind == "wav" { "audio" } else { "image" },
        "mimeType": "../../it", "data": BASE64.encode(bytes),
    });
    update(
        session,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": format!("answer-{prompt}"), "content": content,
        }),
    );
}

/// A call of a model, which has all before it as its input.
fn use_model(session: &str, context: u64) {
    update(
        session,
        json!({ "sessionUpdate": "token_usage", "usage": { "totalTokens": context } }),
    );
    update(
        session,
        json!({ "sessionUpdate": "usage_update", "used": context, "size": 10_000 }),
    );
}

/// Ask for permission in `session`, as the request `id`.
fn ask(session: &str, id: u64, title: &str, kind: &str, input: Value) {
    send(&json!({
        "jsonrpc": "2.0", "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": session,
            "title": "Run command?",
            "subject": {
                "type": "tool_call",
                "toolCall": {
                    "toolCallId": format!("call-{id}"),
                    "title": title,
                    "kind": kind,
                    "rawInput": input,
                },
            },
            "options": [
                { "optionId": "all", "name": "All", "kind": "_allow_all" },
                { "optionId": "always", "name": "Always", "kind": "allow_always" },
                { "optionId": "yes", "name": "Yes", "kind": "allow_once" },
                { "optionId": "no", "name": "No", "kind": "reject_once" },
            ],
        },
    }));
}

fn idle(session: &str, reason: &str) {
    update(
        session,
        json!({ "sessionUpdate": "state_update", "state": "idle", "stopReason": reason }),
    );
}

fn fail(session: &str) {
    update(
        session,
        json!({
            "sessionUpdate": "state_update", "state": "idle", "stopReason": "error",
            "error": { "code": -32603, "message": "out of quota" },
        }),
    );
}

/// Take a prompt into a turn that hangs. Whether the turn is over then.
fn steer(session: &str, prompt: &Value) -> bool {
    let text = prompt[0]["text"].as_str().unwrap_or_default();
    update(
        session,
        json!({
            "sessionUpdate": "user_message", "messageId": format!("steered-{text}"), "content": prompt,
        }),
    );
    say(session, 0, &format!("Heard: {text}. "));
    if text == "finish check" {
        update(
            session,
            json!({
                "sessionUpdate":"tool_call_update", "toolCallId":"check",
                "status":"completed", "rawOutput":{"ok":true},
            }),
        );
        update(
            session,
            json!({"sessionUpdate":"plan_removed","planId":"work"}),
        );
    }
    let is_over = matches!(text, "wrap up" | "finish check");
    if is_over {
        idle(session, "end_turn");
    }
    is_over
}

fn is(kind: &str) -> bool {
    std::env::args().nth(1).as_deref() == Some(kind)
}

/// Where a session's prompts are counted.
fn store(folder: &Path, session: &str) -> PathBuf {
    let kind = std::env::args().nth(1).unwrap_or_default();
    let folder = std::fs::canonicalize(folder).unwrap();
    let folder = folder.display().to_string();
    let folder = folder.replace(|c: char| !c.is_alphanumeric(), "-");
    PathBuf::from(std::env::var_os("HOME").unwrap()).join(format!("{folder}-{kind}{session}"))
}

fn edit(folder: &Path) {
    let old = std::fs::read_to_string(folder.join("a.txt")).unwrap_or_default();
    std::fs::write(folder.join("a.txt"), old + "changed\n").unwrap();
    std::fs::write(folder.join("new.txt"), "new\n").unwrap();
}

fn commit(folder: &Path) {
    for arguments in [&["add", "."][..], &["commit", "-m", "Change a"]] {
        let mut git = std::process::Command::new("git");
        let git = git.args(arguments).current_dir(folder).output().unwrap();
        assert!(git.status.success(), "{git:?}");
    }
}

fn options(model: &str, mode: &str) -> Value {
    let select = |id: &str, current: &str, values: &[&str]| {
        let options = values.iter();
        let options: Vec<Value> = options
            .map(|value| json!({ "value": value, "name": value }))
            .collect();
        json!({
            "configId": id, "name": id, "category": id, "type": "select", "currentValue": current,
            "options": options,
        })
    };
    let mut models = vec!["small", "large"];
    if is("other") {
        models = vec!["small", "medium", "tiny"];
    }
    if is("many") {
        models.extend(["3", "4", "5", "6", "7", "8", "9", "10", "11"]);
    }
    // More than anyone wants to read at once.
    let voices: Vec<Value> = (1..=120)
        .map(|n| {
            let description = format!("Speaks like number {n}");
            json!({ "value": format!("voice-{n}"), "name": format!("Voice {n}"), "description": description })
        })
        .collect();
    if is("levels") && model == "small" {
        return json!([select("model", model, &models)]);
    }
    json!([
        select("model", model, &models),
        select("mode", mode, &["edit", "read-only"]),
        {
            "configId": "voice", "name": "Voice", "type": "select", "currentValue": "voice-1",
            "options": voices,
        },
    ])
}

/// What `agy -p /usage --output-format json` says.
fn tell_usage() {
    let group = |name: &str, model: &str, left: f64| {
        json!({
            "name": name, "description": format!("Models within this group: Other, {model}"),
            "buckets": [{ "id": "week", "window": "weekly", "remaining_fraction": left }],
        })
    };
    let groups = json!([
        group("Some Models", "Large", 0.75),
        group("More Models", "Small", 0.0)
    ]);
    println!("{}", json!({ "command": { "data": { "groups": groups } } }));
}

fn main() {
    if is("-p") {
        return tell_usage();
    }
    let mut sessions: HashMap<String, Session> = HashMap::new();
    let mut deleted = HashSet::new();
    let mut made = 0;
    let new_session = |params: &Value| Session {
        model: "small".into(),
        mode: "edit".into(),
        prompts: 0,
        meta: params["_meta"].clone(),
        folder: params["cwd"].as_str().unwrap().into(),
        server: params["mcpServers"][0].clone(),
        later: None,
    };
    let mut used = 0.0;
    let mut folder = PathBuf::new();
    let mut hanging = HashSet::new();
    // By the ID of our request.
    let mut asking: HashMap<u64, (String, usize)> = HashMap::new();
    let mut asked = 1000;

    let mut lines = std::io::stdin().lock().lines();
    while let Some(line) = lines.next() {
        let Ok(message) = serde_json::from_str::<Value>(&line.unwrap()) else {
            continue;
        };
        let (id, params) = (&message["id"], &message["params"]);
        let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
        let respond = |result: Value| {
            send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        };
        let Some(method) = message["method"].as_str() else {
            // The answer to our permission request.
            let id = id.as_u64().unwrap_or_default();
            if let Some((session, prompt)) = asking.remove(&id) {
                let result = &message["result"];
                let text = match result["outcome"]["optionId"].as_str() {
                    Some(option) => format!("permission: {option}"),
                    None => format!("answer: {}", result["content"]["name"]),
                };
                say(&session, prompt, &text);
                if !hanging.contains(&session) {
                    idle(&session, "end_turn");
                }
            }
            continue;
        };
        if is("slow") && ["session/resume", "session/set_config_option"].contains(&method) {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            std::fs::write(home.join("slow"), method).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        match method {
            "initialize" => {
                let mcp = if is("over-acp") {
                    json!({ "acp": {} })
                } else {
                    json!({ "stdio": {}, "acp": {} })
                };
                let mut about = json!({
                    "protocolVersion": 2,
                    "info": { "name": "fake", "version": "1" },
                    "capabilities": {
                        "session": { "options": {}, "prompt": { "image": {} }, "mcp": mcp },
                        "quota": {},
                    },
                    "_meta": { "fake": { "steering": true }, "steering": { "supported": true } },
                });
                if !is("queues") {
                    let session = &mut about["capabilities"]["session"];
                    session["fork"] = json!({});
                    session["title"] = json!({});
                    session["delete"] = json!({});
                    session["systemPrompt"] = json!({});
                    session["additionalDirectories"] = json!({});
                    session["mcp"]["http"] = json!({});
                }
                if is("claude") {
                    about["info"]["name"] = json!("@agentclientprotocol/claude-agent-acp");
                    about.as_object_mut().unwrap().remove("_meta");
                }
                if is("queues") {
                    about["_meta"]["steering"]["supported"] = json!(false);
                }
                if is("acp") {
                    let can = about["capabilities"].as_object_mut();
                    can.unwrap().remove("quota");
                }
                if is("early") {
                    let session = about["capabilities"]["session"].as_object_mut();
                    session.unwrap().remove("options");
                }
                respond(about);
            }
            "quota/status" if !is("quota") || used < 40.0 => {
                if is("quota") || !sessions.is_empty() {
                    used += 10.0;
                }
                if is("in-session") && used == 0.0 {
                    respond(json!({ "pools": [] }));
                    continue;
                }
                let changes = is("quota") || is("in-session");
                let used = if changes { used } else { 42.0 };
                respond(json!({ "pools": [{
                    "poolId": "plan", "meters": [{ "meterId": "week", "usedPercent": used }],
                }] }));
            }
            "_show_server" => {
                let value = sessions[&session].server["env"][0]["value"]
                    .as_str()
                    .unwrap();
                let text = format!("Received {value} here");
                send(&json!({"jsonrpc":"2.0","method":"_progress","params":{"text":text}}));
                respond(json!({"text":text}));
            }
            "_echo" => {
                let note = |n: u64| {
                    send(&json!({
                        "jsonrpc":"2.0", "method":"_progress", "params":{"n":n}
                    }))
                };
                note(1);
                note(2);
                respond(params.clone());
                note(3);
            }
            "session/set_title" | "session/delete" | "session/resume"
                if deleted.contains(&session) =>
            {
                send(&json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": { "code": -32602, "message": "no such session" },
                }));
            }
            "session/set_title" if params["title"] == "" => {
                send(&json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": { "code": -32602, "message": "empty title" },
                }));
            }
            "session/set_title" => {
                respond(json!({"title": params["title"].as_str().unwrap().trim()}));
            }
            "session/delete" => {
                assert!(!sessions.contains_key(&session));
                deleted.insert(session);
                respond(json!({}));
            }
            "session/close" => {
                sessions.remove(&session);
                respond(json!({}));
            }
            "session/options" => respond(json!({ "configOptions": options("small", "edit") })),
            "session/new" if !Path::new(params["cwd"].as_str().unwrap()).is_dir() => {
                send(&json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": { "code": -32602, "message": "no such folder" },
                }));
            }
            "session/new" | "session/fork" => {
                let mut opened = new_session(params);
                if method == "session/fork" {
                    let Some(source) = sessions.get(&session) else {
                        send(&json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": { "code": -32002, "message": "no such session" },
                        }));
                        continue;
                    };
                    opened.prompts = if params["cursorId"] == "first" {
                        1
                    } else {
                        source.prompts
                    };
                }
                folder = params["cwd"].as_str().unwrap().into();
                made += 1;
                let session = format!("session-{made}");
                sessions.insert(session.clone(), opened);
                respond(json!({
                    "sessionId": session, "configOptions": options("small", "edit"),
                }));
            }
            "session/resume" => {
                let mut opened = new_session(params);
                let prompts = std::fs::read_to_string(store(&opened.folder, &session));
                match prompts {
                    Ok(prompts) => opened.prompts = prompts.parse().unwrap(),
                    Err(_) if session == "stored" => {}
                    Err(_) => {
                        send(&json!({
                            "jsonrpc": "2.0", "id": id,
                            "error": { "code": -32602, "message": "no such session" },
                        }));
                        continue;
                    }
                }
                folder = opened.folder.clone();
                sessions.insert(session, opened);
                respond(json!({ "configOptions": options("small", "edit") }));
            }
            "session/set_config_option" => {
                let open = sessions.get_mut(&session).unwrap();
                let value = params["value"].as_str().unwrap().to_owned();
                match params["configId"].as_str().unwrap() {
                    "model" => open.model = value,
                    _ => open.mode = value,
                }
                respond(json!({ "configOptions": options(&open.model, &open.mode) }));
            }
            "_session/steering" => {
                let is_running = hanging.contains(&session);
                let outcome = if is_running {
                    "injected"
                } else {
                    "promptRequired"
                };
                respond(json!({ "outcome": outcome }));
                if is_running && params["prompt"][0]["text"] == "permission" {
                    asked += 1;
                    ask(&session, asked, "Clean up", "execute", json!({}));
                    asking.insert(asked, (session, 0));
                } else if is_running && steer(&session, &params["prompt"]) {
                    hanging.remove(&session);
                }
            }
            "session/prompt"
                if is("claude")
                    && hanging.contains(&session)
                    && !matches!(
                        params["prompt"][0]["text"].as_str(),
                        Some("too late" | "barely late")
                    ) =>
            {
                respond(json!({ "messageId": "steered" }));
                if steer(&session, &params["prompt"]) {
                    hanging.remove(&session);
                }
            }
            "session/prompt" => {
                let was_hanging = hanging.remove(&session);
                let open = sessions.get_mut(&session).unwrap();
                open.prompts += 1;
                let prompt = open.prompts;
                if was_hanging && params["prompt"][0]["text"] == "barely late" {
                    respond(json!({ "messageId": format!("prompt-{prompt}") }));
                    idle(&session, "end_turn");
                    std::thread::sleep(std::time::Duration::from_millis(100));
                } else if was_hanging {
                    idle(&session, "end_turn");
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                std::fs::write(store(&open.folder, &session), prompt.to_string()).unwrap();
                let text = params["prompt"][0]["text"].as_str().unwrap_or_default();
                let mut text = tool::without_request(text);
                let later = open.later.take();
                if text.starts_with("There is no answer yet")
                    && let Some(later) = &later
                {
                    text = later;
                }
                if text == "short" {
                    say(&session, prompt, "done");
                    idle(&session, "end_turn");
                    respond(json!({ "messageId": format!("prompt-{prompt}") }));
                    continue;
                }
                if !was_hanging || text != "barely late" {
                    respond(json!({ "messageId": format!("prompt-{prompt}") }));
                }
                update(
                    &session,
                    json!({
                        "sessionUpdate": "user_message", "messageId": format!("prompt-{prompt}"),
                        "content": params["prompt"],
                    }),
                );
                update(
                    &session,
                    json!({ "sessionUpdate": "state_update", "state": "running" }),
                );
                let is_willing = (is("says-yes") || is("says-no")) && !open.server.is_null();
                let agrees = is("says-yes") || prompt > 1;
                match text {
                    "mark" => {
                        update(
                            &session,
                            json!({
                                "sessionUpdate": "cursor_update", "cursorId": "first",
                                "capabilities": { "fork": {} },
                            }),
                        );
                        say(&session, prompt, "marked");
                        idle(&session, "end_turn");
                    }
                    "form" => {
                        asked += 1;
                        asking.insert(asked, (session.clone(), prompt));
                        send(&json!({
                            "jsonrpc": "2.0", "id": asked,
                            "method": "elicitation/create",
                            "params": {
                                "requestId": id, "mode": "form", "message": "Which one?",
                                "requestedSchema": {
                                    "type": "object",
                                    "properties": { "name": { "type": "string" } },
                                },
                            },
                        }));
                    }
                    "permission" | "ask to answer" | "ask like it" | "plan" | "child asks" => {
                        let answer = "mcp__agentpool-answer__answer";
                        let command = json!({ "command": ["rm", "-rf", "build"] });
                        let (title, kind, input) = match text {
                            "ask to answer" => (answer, "other", json!({ "count": 1 })),
                            "ask like it" => (answer, "execute", command),
                            "plan" => ("Do it?", "switch_mode", json!({})),
                            _ => ("Clean up", "execute", command),
                        };
                        let mut asker = session.clone();
                        if text == "child asks" {
                            asker = "child".into();
                            let child =
                                json!({ "sessionUpdate": "subagent_update", "sessionId": asker });
                            update(&session, child);
                        }
                        asked += 1;
                        ask(&asker, asked, title, kind, input);
                        asking.insert(asked, (session, prompt));
                    }
                    "other fails" if !is("other") => {
                        say(&session, prompt, "done");
                        idle(&session, "end_turn");
                    }
                    "others fail" | "act and others fail" | "edit and others crash"
                        if is("other") =>
                    {
                        say(&session, prompt, "done");
                        idle(&session, "end_turn");
                    }
                    "edit and others crash" => {
                        edit(&open.folder);
                        return;
                    }
                    "act and others fail" => {
                        update(
                            &session,
                            json!({
                                "sessionUpdate": "tool_call_update", "toolCallId": "act",
                                "title": "Clean up", "kind": "execute", "status": "completed",
                            }),
                        );
                        fail(&session);
                    }
                    "fail" | "other fails" | "others fail" => fail(&session),
                    "files" => {
                        let blocks = params["prompt"].as_array().unwrap().iter().skip(1);
                        let kinds: Vec<_> = blocks
                            .map(|block| {
                                let kind = block["type"].as_str().unwrap();
                                let mime = block["mimeType"].as_str().unwrap_or_default();
                                format!("{kind} {mime}")
                            })
                            .collect();
                        say(&session, prompt, &kinds.join(", "));
                        idle(&session, "end_turn");
                    }
                    "server lengths" => {
                        let lengths: Vec<_> = ["env", "headers"]
                            .into_iter()
                            .filter_map(|field| open.server[field].as_array())
                            .flatten()
                            .map(|pair| pair["value"].as_str().unwrap().len())
                            .collect();
                        say(&session, prompt, &json!(lengths).to_string());
                        idle(&session, "end_turn");
                    }
                    "repeat server value" => {
                        let value = open.server["env"][0]["value"].as_str().unwrap();
                        say(&session, prompt, &format!("Received {value} here"));
                        idle(&session, "end_turn");
                    }
                    "meta" => {
                        say(&session, prompt, &open.meta.to_string());
                        idle(&session, "end_turn");
                    }
                    "pid" => {
                        say(&session, prompt, &std::process::id().to_string());
                        idle(&session, "end_turn");
                    }
                    "where" => {
                        say(&session, prompt, &open.folder.display().to_string());
                        idle(&session, "end_turn");
                    }
                    "edit" | "commit" => {
                        edit(&open.folder);
                        if text == "commit" {
                            commit(&open.folder);
                        }
                        say(&session, prompt, "done");
                        idle(&session, "end_turn");
                    }
                    "edit and hang" => {
                        edit(&open.folder);
                        hanging.insert(session);
                    }
                    _ if text.starts_with("media ") => {
                        let (words, later) = text.split_once('\n').unzip();
                        for word in words.unwrap_or(text).split(' ').skip(1) {
                            say_word(&session, prompt, word);
                        }
                        open.later = later.map(|later| format!("answer\n{later}"));
                        idle(&session, "end_turn");
                    }
                    _ if text.starts_with("shots ") => {
                        let count: usize = text[6..].parse().unwrap();
                        for number in 1..=count {
                            shoot(&session, &format!("{number}"), "other", 100 + number);
                        }
                        shoot(&session, "read", "read", 50);
                        update(
                            &session,
                            json!({ "sessionUpdate": "subagent_update", "sessionId": "child" }),
                        );
                        shoot("child", "sub", "other", 60);
                        say_word(&session, prompt, &format!("png:{}", 100 + count));
                        idle(&session, "end_turn");
                    }
                    _ if text.starts_with("answer later\n") => {
                        open.later = Some(text.replacen(" later", "", 1));
                        say(&session, prompt, "later");
                        idle(&session, "end_turn");
                    }
                    _ if text == "tool" || text.starts_with("answer\n") || is_willing => {
                        let server = open.server.clone();
                        let mut over_acp = |method: &str, params: Value| {
                            send(&json!({
                                "jsonrpc": "2.0", "id": "mcp", "method": "mcp/message",
                                "params": {
                                    "serverId": server["serverId"], "requestId": method,
                                    "method": method, "params": params,
                                },
                            }));
                            loop {
                                let line = lines.next().unwrap().unwrap();
                                let answer: Value = serde_json::from_str(&line).unwrap();
                                if answer["id"] == "mcp" {
                                    return answer["result"]["result"].clone();
                                }
                            }
                        };
                        let said = if server.is_null() {
                            "no tool".into()
                        } else {
                            let sample = format!(
                                "answer\n{}",
                                json!({
                                    "ok": agrees, "done": agrees, "why": "because",
                                    "problems": "some", "result": "green",
                                })
                            );
                            let text = if is_willing { &sample } else { text };
                            tool::use_it(&server, text, &mut over_acp)
                        };
                        say(&session, prompt, &said);
                        idle(&session, "end_turn");
                    }
                    "activity" => {
                        update(
                            &session,
                            json!({
                                "sessionUpdate":"plan_update", "plan":{"type":"items","planId":"work",
                                    "entries":[{"content":"Test","priority":"high","status":"in_progress"}]}
                            }),
                        );
                        update(
                            &session,
                            json!({
                                "sessionUpdate":"tool_call_update","toolCallId":"edit","title":"Edit a.txt",
                                "kind":"edit","status":"completed","rawInput":{"path":"/a.txt"},
                                "locations":[{"path":"/a.txt"}],"rawOutput":"hidden"
                            }),
                        );
                        update(
                            &session,
                            json!({
                                "sessionUpdate":"tool_call_update","toolCallId":"check","title":"Check",
                                "kind":"execute","status":"in_progress","rawInput":{"command":"cargo check"},
                                "content":[{"type":"terminal","terminalId":"term"}]
                            }),
                        );
                        update(
                            &session,
                            json!({
                                "sessionUpdate":"terminal_update","terminalId":"term","command":"cargo check"
                            }),
                        );
                        for _ in 0..2 {
                            update(
                                &session,
                                json!({
                                    "sessionUpdate":"token_usage","usage":{"totalTokens":650,
                                    "inputTokens":600,"outputTokens":50,"cachedReadTokens":500}
                                }),
                            );
                        }
                        say(&session, prompt, "Checking.");
                        hanging.insert(session);
                    }
                    "long activity" => {
                        for i in 0..51 {
                            update(
                                &session,
                                json!({
                                    "sessionUpdate":"tool_call_update","toolCallId":format!("read-{i}"),
                                    "title":"Read","kind":"read","status":"completed",
                                    "rawInput":{"path":"a.txt"},"locations":[{"path":"/a.txt"}]
                                }),
                            );
                        }
                        update(
                            &session,
                            json!({
                                "sessionUpdate":"tool_call_update","toolCallId":"bad","title":"Bad",
                                "status":"failed","rawOutput":{"error":"no file"}
                            }),
                        );
                        update(
                            &session,
                            json!({
                                "sessionUpdate":"tool_call_update","toolCallId":"large","title":"Write",
                                "kind":"edit","status":"failed","locations":[{"path":"/not-written"}],
                                "rawInput":{"content":"あ".repeat(15000)},"rawOutput":"😅".repeat(10000)
                            }),
                        );
                        say(&session, prompt, &format!("old{}end", "é".repeat(1600)));
                        idle(&session, "end_turn");
                    }
                    "call" => {
                        let call = json!({
                            "sessionUpdate": "tool_call_update", "toolCallId": "call", "title": "Read a.txt",
                            "kind": "read", "status": "in_progress", "rawInput": { "path": "a.txt" },
                            "locations": [{ "path": "/a.txt" }],
                        });
                        update(&session, call);
                        let content = json!([{
                            "type": "content", "content": { "type": "text", "text": "what is in it" },
                        }]);
                        // Said twice, it has ended once.
                        for _ in 0..2 {
                            update(
                                &session,
                                json!({
                                    "sessionUpdate": "tool_call_update", "toolCallId": "call",
                                    "status": "completed", "content": content,
                                }),
                            );
                        }
                        say(&session, prompt, "done");
                        idle(&session, "end_turn");
                    }
                    "crash" => return,
                    "careful" => {
                        open.mode = "read-only".into();
                        let options = options(&open.model, &open.mode);
                        update(
                            &session,
                            json!({ "sessionUpdate": "config_option_update", "configOptions": options }),
                        );
                        idle(&session, "end_turn");
                    }
                    "hang" => {
                        hanging.insert(session);
                    }
                    "count tokens" => {
                        for _ in 0..2 {
                            update(
                                &session,
                                json!({
                                    "sessionUpdate":"token_usage",
                                    "usage":{"totalTokens":650,"inputTokens":600,"outputTokens":50,
                                             "cachedReadTokens":500,"cachedWriteTokens":20}
                                }),
                            );
                        }
                        say(&session, prompt, "done");
                        idle(&session, "end_turn");
                    }
                    "use and hang" => {
                        use_model(&session, 1200);
                        hanging.insert(session);
                    }
                    "use" => {
                        use_model(&session, 1200);
                        use_model(&session, 1500);
                        let cost = json!({ "amount": 0.1 + 0.2, "currency": "USD" });
                        update(
                            &session,
                            json!({ "sessionUpdate": "usage_update", "cost": cost }),
                        );
                        say(&session, prompt, "done");
                        idle(&session, "end_turn");
                    }
                    _ if text.starts_with("nested ") => {
                        let spec: Value = serde_json::from_str(&text[7..]).unwrap();
                        let session = session.clone();
                        std::thread::spawn(move || {
                            let mut command =
                                std::process::Command::new(spec["bin"].as_str().unwrap());
                            command
                                .arg("--agents")
                                .arg(spec["agents"].as_str().unwrap())
                                .stdin(std::process::Stdio::piped())
                                .stdout(std::process::Stdio::piped());
                            // Simulate an agent (like Codex) that clears its child environment
                            // except the OS state-dir lookup variables.
                            command.env_clear();
                            for key in [
                                "HOME",
                                "XDG_STATE_HOME",
                                "XDG_CONFIG_HOME",
                                "APPDATA",
                                "LOCALAPPDATA",
                                "PATH",
                                "SYSTEMROOT",
                            ] {
                                if let Some(val) = std::env::var_os(key) {
                                    command.env(key, val);
                                }
                            }
                            let mut child = command.spawn().unwrap();
                            let mut stdin = child.stdin.take().unwrap();
                            let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
                            let request = json!({
                                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                "params": {
                                    "name": spec["tool"],
                                    "arguments": spec["arguments"],
                                    "_meta": {
                                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                        "io.modelcontextprotocol/clientInfo": { "name": "codex", "version": "1" },
                                        "io.modelcontextprotocol/clientCapabilities": {},
                                    },
                                },
                            });
                            writeln!(stdin, "{request}").unwrap();
                            stdin.flush().unwrap();
                            let mut line = String::new();
                            stdout.read_line(&mut line).unwrap();
                            drop(stdin);
                            let _ = child.wait();
                            let reply: Value = serde_json::from_str(&line).unwrap();
                            let text = reply["result"]["content"][0]["text"]
                                .as_str()
                                .unwrap_or(&line);
                            say(&session, prompt, text);
                            idle(&session, "end_turn");
                        });
                    }
                    _ => {
                        let about =
                            format!("{text} (prompt {prompt}, {}, {})", open.model, open.mode);
                        say(&session, prompt, &about);
                        idle(&session, "end_turn");
                    }
                }
            }
            "session/cancel" => {
                // Seen by a test after the server is gone.
                std::fs::write(folder.join("cancelled"), &session).unwrap();
                if hanging.remove(&session) {
                    idle(&session, "cancelled");
                }
            }
            _ if !id.is_null() => send(&json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("no {method} here") },
            })),
            _ => {}
        }
    }
}
