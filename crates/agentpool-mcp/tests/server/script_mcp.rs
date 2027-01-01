//! Script-owned MCP connections to the real stdio example. All credentials are in memory.
use super::*;

fn camera() -> Client {
    let mut client = saved_client();
    let dir = client.folder.path().join("processes");
    std::fs::create_dir(&dir).unwrap();
    let result = client.call(
        "set_mcp_server",
        json!({
            "name":"camera","command":example("fake_mcp"),"args":[dir],
            "env":{"EXAMPLE_TOKEN":"private-example-key"}
        }),
    );
    assert_eq!(result["isError"], false, "{result}");
    assert!(!dir.read_dir().unwrap().any(|e| e.is_ok()));
    client
}

fn stopped(client: &Client, count: usize) {
    let files = client.folder.path().join("processes").read_dir().unwrap();
    let files = files.map(|e| e.unwrap().path()).collect::<Vec<_>>();
    assert_eq!(files.len(), count, "{files:?}");
    for file in files {
        let handle = std::fs::File::open(&file).unwrap();
        handle.try_lock().expect("MCP process still running");
    }
}

fn lookup(client: &mut Client, mut args: Value) -> Value {
    args["cwd"] = json!(client.folder.path());
    let response = client.call("mcp_servers", args);
    assert_eq!(response["isError"], false, "{response}");
    serde_json::from_str(&texts(&response).0).unwrap()
}

#[test]
fn lookup_pages_the_list_and_describes_one_tool() {
    let mut client = camera();
    let page = lookup(&mut client, json!({"tools":"camera"}));
    assert_eq!(
        page["tools"][0],
        json!({"name":"info","description":"Test info.…"})
    );
    assert_eq!(page["next"], 40);
    stopped(&client, 1);
    let more = lookup(&mut client, json!({"tools":"camera","offset":page["next"]}));
    assert_eq!(more["tools"].as_array().unwrap().len(), 3);
    assert!(more.get("next").is_none());
    let tool = lookup(&mut client, json!({"tools":"camera","tool":"info"}));
    assert_eq!(tool["description"], "Test info.\nAnother line.");
    assert_eq!(tool["inputSchema"]["properties"]["label"]["type"], "string");
    stopped(&client, 3);
}

#[test]
fn one_process_per_script_and_no_key_in_script_values() {
    let mut client = camera();
    std::fs::write(
        client.folder.path().join("scripts/child.js"),
        "export default async function() { return (await mcp('camera')).info() }",
    )
    .unwrap();
    let (result, _) = client.script(
        r#"
        const [a,b]=await Promise.all([mcp('camera'),mcp('camera')])
        const first=await a.info({label:'start'})
        const child=await run('child')
        const second=await b.info()
        return {names:Object.keys(a), first, second, child, length:first.key.length,
                description:a.info.description, schema:a.info.inputSchema,
                plain:await a.plain(), special:await b.then(), json:await b.json(), questions:await a.questions()}
    "#,
    );
    assert!(result["names"].as_array().unwrap().contains(&json!("info")));
    assert_eq!(result["first"]["args"]["label"], "start");
    assert_eq!(result["first"]["pid"], result["second"]["pid"]);
    assert_eq!(result["second"]["count"], 2);
    assert_ne!(result["first"]["pid"], result["child"]["pid"]);
    assert_eq!(result["child"]["count"], 1);
    assert_eq!(result["first"]["key"], "got [keyring] here");
    assert_eq!(result["first"]["length"], "private-example-key".len());
    assert_eq!(result["length"], "got [keyring] here".len());
    assert_eq!(result["description"], "Test info.\nAnother line.");
    assert_eq!(result["schema"]["properties"]["label"]["type"], "string");
    assert_eq!(result["plain"], "plain text");
    assert_eq!(result["special"], "plain text");
    assert_eq!(result["json"], json!({"parsed":42}));
    let uri = url::Url::from_directory_path(client.folder.path()).unwrap();
    assert_eq!(result["questions"]["roots"][0]["uri"], uri.as_str());
    assert_eq!(result["questions"]["answer"], "decline");
    assert_eq!(result["questions"]["declined"], true);
    assert_eq!(
        Path::new(result["first"]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        client.folder.path().canonicalize().unwrap()
    );
    stopped(&client, 2);
}

#[test]
fn media_become_files_for_an_agent() {
    let mut client = camera();
    let example = include_str!("../../README.md")
        .split_once("### MCP servers in scripts")
        .unwrap()
        .1
        .split_once("```ts\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    std::fs::write(client.folder.path().join("scripts/inspect.ts"), example).unwrap();
    let (result, _) = client.script(
        r#"
        const shot=await (await mcp("camera")).take_picture()
        const attached=await run('inspect',{agent:'fake',question:'files'})
        return {shot, attached}
    "#,
    );
    let shot = &result["shot"];
    assert_eq!(shot["value"], "done");
    assert!(!shot.to_string().contains("iVBOR"));
    for (i, kind, bytes) in [
        (0, "image/png", &b"\x89PNG\r\n\x1a\n"[..]),
        (1, "audio/wav", b"RIFF1234WAVE"),
    ] {
        let item = &shot["media"][i];
        assert_eq!(item["type"], kind);
        assert_eq!(
            std::fs::read(item["file"].as_str().unwrap()).unwrap(),
            bytes
        );
    }
    assert_eq!(result["attached"], "image image/png");
    stopped(&client, 2);
}

#[test]
fn tool_failure_and_cancellation_stop_the_process() {
    let mut client = camera();
    let (error, _) = client.script_error("return await (await mcp('camera')).fail()");
    assert!(error.contains("Bad label with [keyring]"), "{error}");
    stopped(&client, 1);
    let task = client.start_script("return await (await mcp('camera')).wait()");
    let running =
        client.overview_when(|v| v["scripts"][1]["waits_for"] == json!(["mcp(camera) wait"]));
    assert_eq!(running["scripts"][1]["mcp_servers"], json!(["camera"]));
    client.call(
        "cancel_prompt",
        json!({"script":running["scripts"][1]["id"]}),
    );
    assert!(texts(&client.wait(&task)["result"]).0.contains("cancelled"));
    stopped(&client, 2);
}

#[test]
fn a_dead_server_stays_dead() {
    let mut client = camera();
    let (error, _) = client.script_error(
        r#"
        const camera=await mcp('camera')
        try { await camera.exit() } catch {}
        return await (await mcp('camera')).info()
    "#,
    );
    assert!(
        error.contains("camera") && error.contains("exited"),
        "{error}"
    );
    stopped(&client, 1);
}

#[test]
fn configuration_errors_point_to_the_server_and_missing_key() {
    let mut client = camera();
    let result = client.call(
        "set_mcp_server",
        json!({"name":"missing","command":example("fake_mcp"),"secrets":["API_KEY"]}),
    );
    assert_eq!(result["isError"], false);
    let settings = json!({"mcp_server_presets":[
        {"enabled":false,"server":{"Acp":{"name":"bridge","command":"unused"}}},
        {"enabled":false,"server":{"Stdio":{"name":"app","command":example("fake_mcp"),"args":[client.folder.path().join("processes")]}}}
    ]});
    std::fs::write(
        client.folder.path().join("settings.json"),
        settings.to_string(),
    )
    .unwrap();
    for (name, hint) in [
        ("none", "mcp_servers"),
        ("missing", "API_KEY"),
        ("bridge", "ACP"),
    ] {
        let (error, _) = client.script_error(&format!("await mcp('{name}')"));
        assert!(error.contains(name) && error.contains(hint), "{error}");
        let lookup = client.call("mcp_servers", json!({"tools":name}));
        assert_eq!(lookup["isError"], true, "{lookup}");
        assert!(texts(&lookup).0.contains(hint), "{lookup}");
    }
    let (value, _) = client.script("return await (await mcp('app')).plain()");
    assert_eq!(value, "plain text");
    stopped(&client, 1);
}

#[test]
fn http_checks_keyring_headers_before_connecting() {
    let mut client = saved_client();
    let result = client.call(
        "set_mcp_server",
        json!({
            "name":"remote","url":"unused",
            "headers":{"Authorization":"Bearer private-example-key\n"}
        }),
    );
    assert_eq!(result["isError"], false, "{result}");
    assert!(!result.to_string().contains("private-example-key"));
    let (error, _) = client.script_error("await mcp('remote')");
    assert!(
        error.contains("remote") && error.contains("Authorization"),
        "{error}"
    );
    assert!(!error.contains("private-example-key"), "{error}");
}

#[test]
fn cancel_during_initialization_stops_the_process() {
    let mut client = camera();
    let dir = client.folder.path().join("processes");
    let ready = client.folder.path().join("waiting");
    let result = client.call(
        "set_mcp_server",
        json!({"name":"slow","command":example("fake_mcp"),"args":[dir,ready]}),
    );
    assert_eq!(result["isError"], false, "{result}");
    let task = client.start_script("await mcp('slow')");
    let running = client.overview_when(|_| ready.exists());
    client.call(
        "cancel_prompt",
        json!({"script":running["scripts"][0]["id"]}),
    );
    assert!(texts(&client.wait(&task)["result"]).0.contains("cancelled"));
    // Before initialization completes, rmcp's drop guard reaps the child asynchronously.
    let path = dir.read_dir().unwrap().next().unwrap().unwrap().path();
    client.overview_when(|_| std::fs::File::open(&path).unwrap().try_lock().is_ok());
    stopped(&client, 1);
}
