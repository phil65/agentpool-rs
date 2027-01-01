use super::*;

fn call(client: &mut Client, tool: &str, args: Value) -> Value {
    let result = client.call(tool, args);
    assert_eq!(result["isError"], false, "{result}");
    serde_json::from_str(&texts(&result).0).unwrap()
}

#[test]
fn fork_at_an_announced_cursor_and_report_errors() {
    let mut client = Client::with_tasks();
    for agent in ["fake", "queues"] {
        let info = call(&mut client, "agent_info", json!({"agent":agent}));
        assert_eq!(info["agents"][0]["fork"], agent == "fake");
    }
    client.finish("mark", json!({}));
    client.finish("more", json!({"session":"session-1"}));
    let branch = client.finish("earlier", json!({"fork":"session-1","fork_cursor":"first"}));
    assert_eq!(branch.0, "earlier (prompt 2, small, edit)");
    assert_eq!(branch.1, "session: session-2");
    for (args, reason) in [
        (json!({"fork":"missing"}), "no such session"),
        (json!({"agent":"queues","fork":"x"}), "can't fork"),
        (json!({"fork":"x","session":"y"}), "leave out"),
        (json!({"fork_cursor":"x"}), "needs a session"),
        (
            json!({"fork":"session-1","fork_cursor":"bad"}),
            "no known fork point",
        ),
    ] {
        let failure = client.failure("bad", args);
        assert!(failure.contains(reason), "{failure}");
    }
}

#[test]
fn log_follows_replies_and_shows_what_hooks_sent() {
    let mut client = Client::with_tasks();
    let mut read = json!({"agent":"fake","session":"session-1"});
    assert_eq!(call(&mut client, "acp_log", read.clone())["latest"], 0);
    client.call(
        "set_hook",
        json!({"hook":{
            "id":"change", "when":".message.method == \"session/prompt\"",
            "set":".message | .params.prompt[0].text = \"changed\""
        }}),
    );
    client.finish("original", json!({}));
    let log = call(&mut client, "acp_log", read.clone());
    let rows = log["messages"].as_array().unwrap();
    assert_eq!(rows[0]["message"]["method"], "session/new");
    assert_eq!(rows[1]["message"]["result"]["sessionId"], "session-1");
    read["method"] = json!("session/prompt");
    let pair = call(&mut client, "acp_log", read.clone());
    let rows = pair["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["message"]["params"]["prompt"][0]["text"], "changed");
    assert_eq!(rows[0]["message"]["id"], rows[1]["message"]["id"]);
    read["from"] = json!("agent");
    read["since"] = rows[0]["number"].clone();
    assert_eq!(
        call(&mut client, "acp_log", read.clone())["messages"],
        json!([rows[1]])
    );
    read["since"] = log["latest"].clone();
    client.finish("elsewhere", json!({}));
    assert_eq!(call(&mut client, "acp_log", read)["messages"], json!([]));
}

#[test]
fn log_keeps_the_agent_version_and_pages_back() {
    let mut client = Client::with_tasks();
    client.finish("hello", json!({"agent":"v1"}));
    let init = call(
        &mut client,
        "acp_log",
        json!({"agent":"v1","method":"initialize","from":"agent"}),
    );
    assert_eq!(
        init["messages"][0]["message"]["result"]["protocolVersion"],
        1
    );
    let mut query = json!({"agent":"v1","max_bytes":512});
    let last = call(&mut client, "acp_log", query.clone());
    assert!(last.to_string().len() <= 512);
    assert_eq!(last["more"], true);
    query["before"] = last["messages"][0]["number"].clone();
    let earlier = call(&mut client, "acp_log", query.clone());
    let end = earlier["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(end["number"].as_u64().unwrap() + 1, query["before"]);
}

#[test]
fn raw_sends_extensions_and_stops_at_the_reply() {
    let mut client = Client::with_tasks();
    for (field, invalid) in [("params", json!(5)), ("max_bytes", json!(1))] {
        let args = json!({"agent":"fake","method":"_echo", (field):invalid});
        let failed = client.call("acp_send", args);
        assert_eq!(failed["isError"], true);
        assert!(texts(&failed).0.contains(field));
    }
    assert_eq!(client.overview()["agents"], json!([]));
    let mut args = json!({"agent":"fake","method":"_echo","params":{"data":"hello"}});
    let echo = call(&mut client, "acp_send", args.clone());
    assert_eq!(echo["response"]["result"], args["params"]);
    assert_eq!(echo["notifications"].as_array().unwrap().len(), 2);
    assert_eq!(echo["notifications"][0]["params"]["n"], 1);
    assert_eq!(echo["notifications"][1]["params"]["n"], 2);
    args["max_bytes"] = json!(512);
    args["params"]["data"] = json!("ä".repeat(130));
    let cut = call(&mut client, "acp_send", args.clone());
    assert!(cut.to_string().len() <= 512);
    assert_eq!(cut["response"]["result"], args["params"]);
    assert!(cut["omitted_notifications"].as_u64().unwrap() > 0);
    args["params"]["data"] = json!("ä".repeat(500));
    let cut = call(&mut client, "acp_send", args);
    assert!(cut.to_string().len() <= 512);
    assert!(cut["omitted_response_bytes"].as_u64().unwrap() > 1000);

    let log = call(
        &mut client,
        "acp_log",
        json!({"agent":"fake","method":"_echo","max_bytes":512}),
    );
    assert!(log["messages"][0]["omitted_bytes"].as_u64().unwrap() > 1000);

    let note = json!({"agent":"fake","method":"_note","notification":true,"params":[1]});
    let sent = call(&mut client, "acp_send", note);
    assert!(sent["response"].is_null());
    assert_eq!(sent["notifications"], json!([]));
    let unknown = call(
        &mut client,
        "acp_send",
        json!({"agent":"fake","method":"_missing"}),
    );
    assert_eq!(unknown["response"]["error"]["code"], -32601);
    let log = call(
        &mut client,
        "acp_log",
        json!({"agent":"fake","method":"_note"}),
    );
    let message = &log["messages"][0]["message"];
    assert_eq!(message["params"], json!([1]));
    assert!(message.get("id").is_none());
}

#[test]
fn raw_prompt_passes_hooks_and_questions_but_is_not_a_managed_prompt() {
    let mut client = Client::with_tasks();
    client.finish("hello", json!({}));
    client.call(
        "set_hook",
        json!({"hook":{
            "id":"ask", "when":".message.method == \"session/prompt\"",
            "set":".message | .params.prompt[0].text = \"permission\""
        }}),
    );
    let prompt = json!({"agent":"fake","method":"session/prompt","params":{
        "sessionId":"session-1","prompt":[{"type":"text","text":"original"}]
    }});
    let raw = call(&mut client, "acp_send", prompt);
    assert_eq!(raw["response"]["result"]["messageId"], "prompt-2");
    let start = Instant::now();
    loop {
        let log = call(
            &mut client,
            "acp_log",
            json!({
                "agent":"fake","method":"session/request_permission","from":"client","session":"session-1"
            }),
        );
        if let Some(row) = log["messages"].get(0) {
            assert_eq!(row["message"]["result"]["outcome"]["optionId"], "no");
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{log}");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(client.overview()["prompts"], json!([]));
    let cancel = client.call(
        "cancel_prompt",
        json!({"agent":"fake","session":"session-1"}),
    );
    assert!(texts(&cancel).0.contains("No prompt runs"));
}

#[test]
fn session_titles_are_set_before_the_prompt_and_are_best_effort() {
    let mut client = Client::with_tasks();
    for agent in ["fake", "queues"] {
        let info = call(&mut client, "agent_info", json!({"agent":agent}));
        assert_eq!(info["agents"][0]["title"], agent == "fake");
        assert_eq!(info["agents"][0]["delete"], agent == "fake");
    }
    client.finish("first", json!({"title":"Review"}));
    client.finish("more", json!({"session":"session-1","title":"Done"}));
    let log = call(
        &mut client,
        "acp_log",
        json!({"agent":"fake","session":"session-1","from":"client"}),
    );
    let messages = log["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| &row["message"]);
    let sequence: Vec<_> = messages
        .filter_map(|message| match message["method"].as_str()? {
            "session/set_title" => message["params"]["title"].as_str(),
            "session/prompt" => Some("prompt"),
            _ => None,
        })
        .collect();
    assert_eq!(sequence, ["Review", "prompt", "Done", "prompt"]);
    let (text, about) = client.finish("again", json!({"session":"session-1","title":""}));
    assert!(text.starts_with("again (prompt"), "{text}");
    assert!(
        about.contains("title not set") && about.contains("empty title"),
        "{about}"
    );
    let (text, about) = client.finish("go", json!({"agent":"queues","title":"Ignored"}));
    assert!(text.starts_with("go (prompt"), "{text}");
    assert!(about.contains("title not set"), "{about}");
    for (field, value) in [("title", json!("test")), ("remove", json!(true))] {
        let result = client.call(
            "set_session",
            json!({"agent":"queues","session":"session-1",(field):value}),
        );
        assert_eq!(result["isError"], true, "{result}");
        assert!(texts(&result).0.contains("agent_info"), "{result}");
    }
}

#[test]
fn set_session_addresses_stored_ids_and_reports_agent_errors() {
    let mut client = Client::with_tasks();
    for args in [json!({"title":"Name","remove":true}), json!({})] {
        let mut args = args;
        args["agent"] = json!("fake");
        args["session"] = json!("stored");
        let answer = client.call("set_session", args);
        assert!(texts(&answer).0.contains("either"), "{answer}");
    }
    let renamed = call(
        &mut client,
        "set_session",
        json!({"agent":"fake","session":"stored","title":" Old notes "}),
    );
    assert_eq!(renamed, json!({"session":"stored","title":"Old notes"}));
    let deleted = call(
        &mut client,
        "set_session",
        json!({"agent":"fake","session":"stored","remove":true}),
    );
    assert_eq!(deleted, json!({"session":"stored","removed":true}));
    let log = call(
        &mut client,
        "acp_log",
        json!({"agent":"fake","from":"client"}),
    );
    for row in log["messages"].as_array().unwrap() {
        assert!(
            !matches!(
                row["message"]["method"].as_str(),
                Some("session/new" | "session/resume")
            ),
            "{log}"
        );
    }
    for args in [json!({"title":"Gone"}), json!({"remove":true})] {
        let mut args = args;
        args["agent"] = json!("fake");
        args["session"] = json!("stored");
        let result = client.call("set_session", args);
        assert_eq!(result["isError"], true, "{result}");
        assert!(texts(&result).0.contains("no such session"), "{result}");
    }
}

#[test]
fn deletion_refuses_a_busy_session_and_forgets_it_on_success() {
    let mut client = Client::with_tasks();
    let task = client.start("hang", json!({}));
    client.overview_when(|v| v["prompts"][0]["session"] == "session-1");
    let remove = json!({"agent":"fake","session":"session-1","remove":true});
    let busy = client.call("set_session", remove.clone());
    assert!(texts(&busy).0.contains("cancel_prompt"), "{busy}");
    client.call(
        "cancel_prompt",
        json!({"agent":"fake","session":"session-1"}),
    );
    client.wait(&task);
    // Wait for the agent to stop and release the turn.
    client.finish("done", json!({"session":"session-1","delivery":"queue"}));
    let deleted = call(&mut client, "set_session", remove);
    assert_eq!(deleted, json!({"session":"session-1","removed":true}));
    let missing = client.call("session_activity", json!({"session":"session-1"}));
    assert!(texts(&missing).0.contains("past_sessions"), "{missing}");
    let failed = client.failure(
        "again",
        json!({"session":"session-1","system_prompt":"fresh"}),
    );
    assert!(failed.contains("no such session"), "{failed}");
    assert_eq!(client.finish("next", json!({})).1, "session: session-2");
}
