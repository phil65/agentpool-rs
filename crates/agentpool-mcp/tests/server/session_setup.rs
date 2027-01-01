use super::*;

/// The keyring lives in the server process. Give each test a new one and its own config.
fn client() -> Client {
    client_with_idle("600")
}

fn client_with_idle(seconds: &str) -> Client {
    let folder = folder();
    let mut command = server(&folder);
    command
        .args(["--alone", "--idle", seconds])
        .env("AGENTPOOL_MCP_TEST_MEMORY_STORE", "1");
    Client::of(command, &folder, can_all())
}

fn call(client: &mut Client, tool: &str, args: Value) -> Value {
    let result = client.call(tool, args);
    assert_eq!(result["isError"], false, "{result}");
    serde_json::from_str(&texts(&result).0).unwrap()
}

fn sent(client: &mut Client, method: &str) -> Value {
    let log = call(
        client,
        "acp_log",
        json!({"agent":"fake","method":method,"from":"client"}),
    );
    let messages = log["messages"].as_array().unwrap();
    messages.last().expect(method)["message"]["params"].clone()
}

#[test]
fn setup_reaches_new_fork_and_resume_alongside_the_answer_tool() {
    let mut client = client();
    let settings = client.folder.path().join("settings.json");
    let app = json!({"other_setting":42, "mcp_server_presets":[{
        "enabled":false, "server":{"Http":{"name":"docs","url":"https://docs.example/mcp","headers":{"X-Lang":"de"}}}
    }]}).to_string();
    std::fs::write(&settings, &app).unwrap();
    let extra = client.folder.path().join("other");
    std::fs::create_dir(&extra).unwrap();
    let extra = extra.canonicalize().unwrap();
    let set =
        json!({"name":"local","command":"example-server","args":["start"],"env":{"LANG":"C"}});
    call(&mut client, "set_mcp_server", set);
    let list = call(&mut client, "mcp_servers", json!({}));
    assert_eq!(list["servers"][0]["source"], "mcp_servers.json");
    assert_eq!(list["servers"][1]["source"], "settings.json");

    for (method, mut args) in [
        ("session/new", json!({})),
        ("session/fork", json!({"fork":"session-1"})),
        ("session/resume", json!({"session":"stored"})),
    ] {
        args["schema"] = count();
        args["system_prompt"] = json!("Check the docs.");
        args["directories"] = json!([extra]);
        args["mcp_servers"] = json!(["local", "docs"]);
        let answer = client.finish("answer\n{\"count\": 2}", args);
        assert_eq!(answer.0, r#"{"count":2}"#);
        let params = sent(&mut client, method);
        assert_eq!(params["systemPrompt"]["mode"], "append", "{method}");
        assert_eq!(
            params["systemPrompt"]["content"][0]["text"],
            "Check the docs."
        );
        assert_eq!(params["additionalDirectories"], json!([extra]));
        let servers = &params["mcpServers"];
        assert_eq!(servers[0]["name"], "agentpool-answer");
        assert_eq!(servers[1]["name"], "local");
        assert_eq!(servers[1]["args"], json!(["start"]));
        assert_eq!(servers[1]["env"][0], json!({"name":"LANG","value":"C"}));
        assert_eq!(servers[2]["name"], "docs");
        assert_eq!(
            servers[2]["headers"][0],
            json!({"name":"X-Lang","value":"de"})
        );
    }
    assert_eq!(std::fs::read_to_string(settings).unwrap(), app);
}

#[test]
fn keys_stay_out_of_files_and_lists_and_survive_removing_a_shadow() {
    let mut client = client();
    let settings = client.folder.path().join("settings.json");
    let file = client.folder.path().join("mcp_servers.json");
    let app = json!({"mcp_server_presets":[{
        "server":{"Stdio":{"name":"source","command":"from-app","env":{"OLD_PASSWORD":"hidden"}}},
        "secret_keys":["GITHUB_TOKEN"]
    }]})
    .to_string();
    std::fs::write(&settings, &app).unwrap();
    let first = call(&mut client, "mcp_servers", json!({}));
    assert!(!first.to_string().contains("hidden"));
    assert_eq!(first["servers"][0]["missing"], json!(["GITHUB_TOKEN"]));
    let set =
        json!({"name":"source","command":"ours","env":{"GITHUB_TOKEN":"test-value","LANG":"C"}});
    let saved = call(&mut client, "set_mcp_server", set);
    assert_eq!(saved["secrets"], json!(["GITHUB_TOKEN"]));
    assert_eq!(saved["missing"], json!([]));
    let list = call(&mut client, "mcp_servers", json!({}));
    assert_eq!(list["servers"][0], saved);
    assert_eq!(list["servers"][1]["shadowed"], true);
    assert_eq!(list["servers"][1]["missing"], json!([]));
    let stored = std::fs::read_to_string(&file).unwrap();
    assert!(stored.contains("GITHUB_TOKEN"));
    for shown in [stored, saved.to_string(), list.to_string()] {
        assert!(!shown.contains("test-value"));
    }
    let ask = json!({"mcp_servers":["source"]});
    assert_eq!(client.finish("server lengths", ask.clone()).0, "[10,1]");
    let ours = &sent(&mut client, "session/new")["mcpServers"][0];
    assert!(ours["command"].as_str().unwrap().ends_with("ours"));
    assert_eq!(
        ours["env"][0],
        json!({"name":"GITHUB_TOKEN","value":"[keyring]"})
    );
    call(
        &mut client,
        "set_mcp_server",
        json!({"name":"source","remove":true}),
    );
    let list = call(&mut client, "mcp_servers", json!({}));
    assert_eq!(list["servers"].as_array().unwrap().len(), 1);
    assert_eq!(list["servers"][0]["source"], "settings.json");
    assert_eq!(list["servers"][0]["missing"], json!([]));
    assert_eq!(client.finish("server lengths", ask).0, "[10,6]");
    let theirs = &sent(&mut client, "session/new")["mcpServers"][0];
    assert!(theirs["command"].as_str().unwrap().ends_with("from-app"));
    assert_eq!(theirs["env"][0]["value"], "[keyring]");
    let log = call(&mut client, "acp_log", json!({"agent":"fake"}));
    assert!(!log.to_string().contains("test-value"));
    assert_eq!(std::fs::read_to_string(settings).unwrap(), app);
}

#[test]
fn a_missing_key_stops_the_prompt_and_names_the_server_and_key() {
    let mut client = client();
    let mut set =
        json!({"name":"web","url":"https://example.com","secrets":["Authorization","X-Custom"]});
    let saved = call(&mut client, "set_mcp_server", set.clone());
    assert_eq!(saved["missing"], json!(["Authorization", "X-Custom"]));
    let ask = json!({"mcp_servers":["web"]});
    let error = client.failure("hello", ask.clone());
    assert!(
        error.contains("web") && error.contains("X-Custom") && error.contains("Authorization"),
        "{error}"
    );
    let log = call(
        &mut client,
        "acp_log",
        json!({"agent":"fake","method":"session/new"}),
    );
    assert_eq!(log["messages"], json!([]));
    set["headers"] = json!({"Authorization":"Bearer secret1","X-Custom":"secret2"});
    let updated = call(&mut client, "set_mcp_server", set);
    assert_eq!(updated["missing"], json!([]));
    let file = std::fs::read_to_string(client.folder.path().join("mcp_servers.json")).unwrap();
    for secret in ["secret1", "secret2"] {
        assert!(!updated.to_string().contains(secret) && !file.contains(secret));
    }
    assert_eq!(client.finish("server lengths", ask).0, "[14,7]");
    let headers = &sent(&mut client, "session/new")["mcpServers"][0]["headers"];
    assert_eq!(headers[0]["value"], "[keyring]");
    assert_eq!(headers[1]["value"], "[keyring]");
}

#[test]
fn check_capabilities_and_refuse_setup_that_would_be_ignored() {
    let mut client = client();
    let dir = client.folder.path().to_owned();
    call(
        &mut client,
        "set_mcp_server",
        json!({"name":"web","url":"https://example.com"}),
    );
    call(
        &mut client,
        "set_mcp_server",
        json!({"name":"files","command":"files"}),
    );
    for agent in ["fake", "queues"] {
        let info = call(&mut client, "agent_info", json!({"agent":agent}));
        let offer = &info["agents"][0];
        assert_eq!(offer["system_prompt"], agent == "fake");
        assert_eq!(offer["directories"], agent == "fake");
        assert_eq!(offer["mcp_servers"]["http"], agent == "fake");
        assert_eq!(offer["mcp_servers"]["stdio"], true);
    }
    for (args, reason) in [
        (
            json!({"agent":"queues","system_prompt":"x"}),
            "system_prompt",
        ),
        (json!({"agent":"queues","directories":[dir]}), "directories"),
        (json!({"agent":"queues","mcp_servers":["web"]}), "web"),
        (json!({"agent":"over-acp","mcp_servers":["files"]}), "files"),
    ] {
        let error = client.failure("no", args);
        assert!(
            error.contains(reason) && error.contains("agent_info"),
            "{error}"
        );
    }
    let relative = client.failure("no", json!({"directories":["rel"]}));
    assert!(relative.contains("absolute"), "{relative}");
    let unknown = client.failure("no", json!({"mcp_servers":["absent"]}));
    assert!(unknown.contains("absent"), "{unknown}");
    client.finish("go", json!({"session":"stored"}));
    for mut args in [
        json!({"system_prompt":"more"}),
        json!({"directories":[dir]}),
        json!({"mcp_servers":["web"]}),
    ] {
        args["session"] = json!("stored");
        let open = client.failure("no", args.clone());
        assert!(
            open.contains("already knows") && open.contains("fork"),
            "{open}"
        );
        args["delivery"] = json!("steer");
        let steer = client.failure("no", args);
        assert!(
            steer.contains("steer") && steer.contains(r#"or use "queue""#),
            "{steer}"
        );
    }
}

#[test]
fn a_script_can_set_up_a_session_and_its_servers_are_looked_up_again_on_reopen() {
    let mut client = client();
    let mut set = json!({"name":"source","command":"from-script"});
    call(&mut client, "set_mcp_server", set.clone());
    let args = json!({"agent":"fake","prompt":"hello","system_prompt":"Read.","directories":[client.folder.path()],"mcp_servers":["source"]});
    let script = json!({"cwd":client.folder.path(),"code":format!("return await ask({args})")});
    let created = client.call("run_script", script);
    let state = client.wait(created["taskId"].as_str().unwrap());
    assert_eq!(state["status"], "completed", "{state}");
    let original = sent(&mut client, "session/new");
    assert_eq!(original["systemPrompt"]["content"][0]["text"], "Read.");
    assert_eq!(original["mcpServers"][0]["name"], "source");
    set["args"] = json!(["changed"]);
    call(&mut client, "set_mcp_server", set);
    // Adding the answer tool closes the session and opens it again.
    client.finish(
        "answer\n{\"count\": 1}",
        json!({"session":"session-1","schema":count()}),
    );
    let reopened = sent(&mut client, "session/resume");
    assert_eq!(reopened["systemPrompt"], original["systemPrompt"]);
    assert_eq!(
        reopened["additionalDirectories"],
        original["additionalDirectories"]
    );
    assert_eq!(reopened["mcpServers"][1]["args"], json!(["changed"]));
}

#[test]
fn v1_load_gets_stdio_and_unsupported_fields_fail_before_loading() {
    let mut client = client();
    call(
        &mut client,
        "set_mcp_server",
        json!({"name":"source","command":"example-server"}),
    );
    let ask = json!({"agent":"v1","session":"stored","mcp_servers":["source"]});
    let mut unsupported = ask.clone();
    unsupported["system_prompt"] = json!("Extra");
    let error = client.failure("no", unsupported);
    assert!(
        error.contains("system_prompt") && error.contains("agent_info"),
        "{error}"
    );
    client.finish("go", ask);
    let log = call(
        &mut client,
        "acp_log",
        json!({"agent":"v1","method":"session/load","from":"client"}),
    );
    let rows = log["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["message"]["params"]["mcpServers"][0]["name"],
        "source"
    );
}

#[test]
fn bad_configs_do_not_overwrite_either_file() {
    let mut client = client();
    let app = client.folder.path().join("settings.json");
    std::fs::write(&app, r#"{"mcp_server_presets":[{"server":{"Http":{"name":"app","url":"https://example.com"}}}]}"#).unwrap();
    let saved = std::fs::read(&app).unwrap();
    for args in [
        json!({"name":"app","remove":true}),
        json!({"name":"app","command":"cmd","url":"https://example.com"}),
        json!({"name":"app","url":"https://example.com","env":{"FOO":"x"}}),
    ] {
        assert_eq!(client.call("set_mcp_server", args)["isError"], true);
    }
    let file = client.folder.path().join("mcp_servers.json");
    assert!(!file.exists());
    std::fs::write(&file, "broken").unwrap();
    let set = client.call(
        "set_mcp_server",
        json!({"name":"app","command":"example-server"}),
    );
    assert_eq!(set["isError"], true);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "broken");
    assert_eq!(std::fs::read(&app).unwrap(), saved);
}

#[test]
fn masked_values_in_debug_tools_answers_and_script_events() {
    let mut client = client();
    let secret = "test-\"quoted\"-\\token";
    call(
        &mut client,
        "set_mcp_server",
        json!({
            "name":"private","command":"example","env":{"API_KEY":secret}
        }),
    );
    let shown = "Received [keyring] here";
    let args = json!({"mcp_servers":["private"]});
    assert_eq!(client.finish("repeat server value", args).0, shown);
    let activity = call(
        &mut client,
        "session_activity",
        json!({"session":"session-1"}),
    );
    assert_eq!(activity["answer"], shown);
    let raw = call(
        &mut client,
        "acp_send",
        json!({
            "agent":"fake","method":"_show_server","params":{"sessionId":"session-1"}
        }),
    );
    assert_eq!(raw["response"]["result"]["text"], shown);
    assert_eq!(raw["notifications"][0]["params"]["text"], shown);
    let log = sent(&mut client, "session/new");
    assert_eq!(log["mcpServers"][0]["env"][0]["value"], "[keyring]");
    let log = call(
        &mut client,
        "acp_log",
        json!({"agent":"fake","method":"_progress"}),
    );
    assert_eq!(log["messages"][0]["message"]["params"]["text"], shown);

    // Check what the caller's code sees, before it can transform the original value.
    let trial = call(
        &mut client,
        "try_hook",
        json!({"agent":"fake",
            "when":r#"select(.message.method == "session/new") | .message.params.mcpServers[0].env[0].value | length"#
        }),
    );
    assert_eq!(trial["last"][0]["match"], "[keyring]".len(), "{trial}");
    let script = json!({"cwd":client.folder.path(),"code":r#"
        const answer = await ask({agent:"fake",session:"session-1",prompt:"repeat server value"});
        const ended = await event("turn_ended", {timeout: 2000});
        return [answer.text.length, ended.text.length];
    "#});
    let created = client.call("run_script", script);
    let state = client.wait(created["taskId"].as_str().unwrap());
    assert_eq!(state["status"], "completed", "{state}");
    let lengths: Value = serde_json::from_str(&texts(&state["result"]).0).unwrap();
    assert_eq!(lengths, json!([shown.len(), shown.len()]));
}

#[test]
fn idle_cleanup_does_not_make_a_known_session_accept_new_setup() {
    let mut client = client_with_idle("0.1");
    call(
        &mut client,
        "set_mcp_server",
        json!({"name":"source","command":"example"}),
    );
    let initial = json!({"system_prompt":"Original","directories":[client.folder.path()],"mcp_servers":["source"]});
    client.finish("first", initial);
    let first = sent(&mut client, "session/new");
    for mut change in [
        json!({"system_prompt":"Replacement"}),
        json!({"directories":[]}),
        json!({"mcp_servers":[]}),
    ] {
        client.wait_for_end_of_agents();
        change["session"] = json!("session-1");
        let error = client.failure("change", change);
        assert!(
            error.contains("only counts when a session is opened") && error.contains("fork"),
            "{error}"
        );
    }
    client.finish("again", json!({"session":"session-1"}));
    let resumed = sent(&mut client, "session/resume");
    for field in ["systemPrompt", "additionalDirectories", "mcpServers"] {
        assert_eq!(resumed[field], first[field], "{field}");
    }
}
