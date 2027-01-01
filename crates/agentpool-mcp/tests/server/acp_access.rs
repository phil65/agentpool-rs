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
