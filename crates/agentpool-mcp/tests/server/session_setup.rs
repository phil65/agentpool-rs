use super::*;

/// The keyring lives in the server process. Give each test a new one and its own config.
fn client() -> Client {
    let folder = folder();
    let mut command = server(&folder);
    command
        .arg("--alone")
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
    client.finish("hello", ask.clone());
    let ours = &sent(&mut client, "session/new")["mcpServers"][0];
    assert!(ours["command"].as_str().unwrap().ends_with("ours"));
    assert_eq!(
        ours["env"][0],
        json!({"name":"GITHUB_TOKEN","value":"test-value"})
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
    client.finish("hello", ask);
    let theirs = &sent(&mut client, "session/new")["mcpServers"][0];
    assert!(theirs["command"].as_str().unwrap().ends_with("from-app"));
    assert_eq!(theirs["env"][0]["value"], "test-value");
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
    client.finish("go", ask);
    let headers = &sent(&mut client, "session/new")["mcpServers"][0]["headers"];
    assert_eq!(headers[0]["value"], "Bearer secret1");
    assert_eq!(headers[1]["value"], "secret2");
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
        assert!(open.contains("already open"), "{open}");
        args["delivery"] = json!("steer");
        let steer = client.failure("no", args);
        assert!(steer.contains("steer"), "{steer}");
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
