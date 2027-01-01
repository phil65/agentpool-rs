use super::*;

fn isolated(folder: &Folder) -> Command {
    let mut command = server(folder);
    command
        .arg("--alone")
        .env("AGENTPOOL_MCP_TEST_MEMORY_STORE", "1")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("SYSTEM_ONE_API_KEY")
        .env_remove("SYSTEM_ONE_BASE_URL");
    command
}

#[test]
fn providers_receive_the_model_and_assets_and_keys_are_masked() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let folder = folder();
    std::fs::write(folder.path().join("shape.png"), b"png").unwrap();
    let mut command = isolated(&folder);
    command
        .env("OPENROUTER_API_KEY", "dummy-credential")
        .env("AGENTPOOL_MCP_TEST_DECISIONS_URL", &url)
        .env("SYSTEM_ONE_BASE_URL", &url);
    let mut client = Client::of(command, &folder, can_all());
    let http = std::thread::spawn(move || {
        for (path, model) in [
            ("/decisions", "~typesafe/jev-latest"),
            ("/v1/systemone", "classifier"),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut header).unwrap(), 0);
            }
            assert!(header.starts_with(&format!("POST {path} ")), "{header}");
            let header = header.to_lowercase();
            let len = header
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut bytes = vec![0; len];
            reader.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["state"], "build");
            assert_eq!(body["trace"]["id"], 42);
            assert!(body.get("cwd").is_none() && body.get("files").is_none());
            if path == "/decisions" {
                assert!(header.contains("authorization: bearer dummy-credential"));
                assert_eq!(
                    body["assets"]["shape.png"],
                    json!({"type":"image","format":"png","data_base64":BASE64.encode(b"png")})
                );
            } else {
                assert!(!header.contains("authorization:"));
            }
            let response=json!({"model":model,"answers":{"build":{"type":"noul","noul":0.9}},"note":"echo dummy-credential"}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
        }
    });
    let mut request = json!({"state":"build","questions":{"build":{"type":"noul","instructions":"Build?"}},"trace":{"id":42}});
    let mut images = request.clone();
    images["cwd"] = json!(folder.path());
    images["files"] = json!(["shape.png"]);
    let answer = client.call("decide", images);
    let answer: Value = serde_json::from_str(&texts(&answer).0).unwrap();
    assert_eq!(answer["note"], "echo [keyring]");
    assert_eq!(answer["answers"]["build"]["noul"], 0.9);
    request["model"] = json!("system-one:classifier");
    let task = client.call(
        "run_script",
        json!({
            "code":"const reply = await decide(args); return [reply.model, reply.note.length]",
            "args":request
        }),
    );
    let reply = client.wait(task["taskId"].as_str().unwrap());
    assert_eq!(
        texts(&reply["result"]).0,
        json!(["classifier", "echo [keyring]".len()]).to_string(),
        "{reply}"
    );
    http.join().unwrap();
}

#[test]
fn missing_provider_settings_say_what_to_set() {
    let folder = folder();
    let mut client = Client::of(isolated(&folder), &folder, can_all());
    let mut error = |model| {
        texts(&client.call(
            "decide",
            json!({"model":model,"questions":{"x":{"type":"noul"}}}),
        ))
        .0
    };
    let key = error("abc");
    assert!(
        key.contains("decisions/openrouter") && key.contains("OPENROUTER_API_KEY"),
        "{key}"
    );
    assert!(error("system-one:abc").contains("SYSTEM_ONE_BASE_URL"));
    #[cfg(not(feature = "local-decisions"))]
    assert!(error("local:abc").contains("local-decisions"));
}
