use std::collections::BTreeMap;

use mcp_registry::{
    ConfigFieldKind, Error, IconTheme, LocalTransport, RemoteTransportKind, ResolveValues,
    ResolvedServer, ServerDetail, ServerListResponse, ServerStatus, collect_option_fields,
    preferred_option, resolve_server,
};

const REAL_V01_LIST_JSON: &str = r#"{
  "servers": [
    {
      "server": {
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": "io.github.example/filesystem",
        "title": "Filesystem MCP",
        "description": "Secure local filesystem access for AI agents.",
        "version": "1.2.3",
        "websiteUrl": "https://example.com/fs",
        "repository": {
          "url": "https://github.com/example/mcp-fs",
          "source": "github",
          "subfolder": "servers/fs"
        },
        "icons": [
          { "src": "https://example.com/light.png", "theme": "light", "mimeType": "image/png" },
          { "src": "https://example.com/dark.png", "theme": "dark", "mimeType": "image/png" }
        ],
        "packages": [
          {
            "registryType": "npm",
            "registryBaseUrl": "https://registry.npmjs.org",
            "identifier": "@example/mcp-filesystem",
            "version": "1.2.3",
            "runtimeHint": "npx",
            "transport": { "type": "stdio" },
            "runtimeArguments": [
              { "type": "positional", "value": "-y" }
            ],
            "packageArguments": [
              { "type": "named", "name": "--root", "valueHint": "root_dir", "isRequired": true, "description": "Allowed root" },
              { "type": "named", "name": "--readonly", "format": "boolean", "default": "true" }
            ],
            "environmentVariables": [
              { "name": "API_TOKEN", "isRequired": true, "isSecret": true, "description": "Secret token" },
              { "name": "LOG_LEVEL", "default": "info" }
            ]
          }
        ]
      },
      "_meta": {
        "io.modelcontextprotocol.registry/official": {
          "status": "active",
          "isLatest": true,
          "publishedAt": "2026-01-15T10:00:00Z"
        }
      }
    },
    {
      "server": {
        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
        "name": "com.acme/cloud-search",
        "description": "Hosted semantic search endpoint.",
        "version": "2.0.0",
        "remotes": [
          {
            "type": "streamable-http",
            "url": "https://{region}.acme.com/mcp",
            "variables": {
              "region": { "isRequired": true, "default": "us-east", "choices": ["us-east", "eu-west"] }
            },
            "headers": [
              {
                "name": "Authorization",
                "value": "Bearer {api_key}",
                "isRequired": true,
                "variables": {
                  "api_key": { "isRequired": true, "isSecret": true, "description": "Acme API key" }
                }
              }
            ]
          }
        ]
      },
      "_meta": {
        "io.modelcontextprotocol.registry/official": {
          "status": "deprecated",
          "isLatest": false
        }
      }
    }
  ],
  "metadata": {
    "nextCursor": "com.acme/cloud-search:2.0.0",
    "count": 2
  }
}"#;

#[test]
fn parses_v01_list_response_metadata_icons_and_helpers() {
    let parsed: ServerListResponse =
        serde_json::from_str(REAL_V01_LIST_JSON).expect("valid v0.1 list JSON");
    assert_eq!(parsed.servers.len(), 2);
    assert_eq!(
        parsed.metadata.next_cursor.as_deref(),
        Some("com.acme/cloud-search:2.0.0")
    );
    assert_eq!(parsed.metadata.count, Some(2));

    let first = &parsed.servers[0];
    assert!(first.is_active());
    assert!(first.is_latest());
    assert_eq!(
        first.official_meta().unwrap().status,
        Some(ServerStatus::Active)
    );
    assert_eq!(first.server.display_title(), "Filesystem MCP");
    assert_eq!(first.server.primary_url(), Some("https://example.com/fs"));
    assert_eq!(
        first.server.preferred_icon(true).unwrap().theme,
        Some(IconTheme::Dark)
    );
    assert_eq!(
        first.server.preferred_icon(false).unwrap().theme,
        Some(IconTheme::Light)
    );
    assert_eq!(first.server.transport_badges(), vec!["npm"]);
    assert!(first.server.matches_query("filesystem"));
    assert!(first.server.matches_query("mcp-fs"));
    assert!(!first.server.matches_query("nonexistent"));

    let second = &parsed.servers[1];
    assert!(!second.is_active());
    assert!(!second.is_latest());
    assert_eq!(second.server.display_title(), "cloud-search");
    assert_eq!(second.server.transport_badges(), vec!["streamable-http"]);
}

#[test]
fn resolves_npm_package_and_validates_missing_required_inputs() {
    let parsed: ServerListResponse = serde_json::from_str(REAL_V01_LIST_JSON).unwrap();
    let server = &parsed.servers[0].server;
    let opt = preferred_option(server).expect("preferred option");
    assert_eq!(opt.badge(), "npm");
    assert_eq!(opt.required_runtime(), Some("npx"));

    let fields = collect_option_fields(opt);
    assert_eq!(fields.len(), 4);
    assert!(fields.iter().any(|f| f.key == "API_TOKEN"
        && f.is_required
        && f.is_secret
        && f.kind == ConfigFieldKind::EnvVar));
    assert!(
        fields
            .iter()
            .any(|f| f.key == "--root" && f.is_required && f.kind == ConfigFieldKind::Argument)
    );

    // Missing required inputs -> descriptive error
    let err = resolve_server(server, &ResolveValues::new()).unwrap_err();
    match err {
        Error::MissingRequiredInputs(keys) => {
            assert_eq!(keys, vec!["API_TOKEN", "--root"]);
        }
        other => panic!("expected MissingRequiredInputs, got {other:?}"),
    }

    // Supplying required values produces exact npx command (without duplicating `-y`)
    let values = ResolveValues::new()
        .with("API_TOKEN", "tok-123")
        .with("--root", "/workspace");
    let resolved = resolve_server(server, &values).expect("resolved stdio");
    assert_eq!(
        resolved,
        ResolvedServer::Stdio {
            command: "npx".into(),
            args: vec![
                "-y".into(),
                "@example/mcp-filesystem@1.2.3".into(),
                "--root".into(),
                "/workspace".into(),
                "--readonly".into(),
            ],
            env: BTreeMap::from([
                ("API_TOKEN".into(), "tok-123".into()),
                ("LOG_LEVEL".into(), "info".into()),
            ]),
        }
    );
}

#[test]
fn resolves_remote_url_and_header_template_variables() {
    let parsed: ServerListResponse = serde_json::from_str(REAL_V01_LIST_JSON).unwrap();
    let server = &parsed.servers[1].server;
    let opt = preferred_option(server).expect("remote option");
    assert_eq!(opt.badge(), "streamable-http");
    assert_eq!(opt.required_runtime(), None);

    let fields = collect_option_fields(opt);
    assert!(
        fields
            .iter()
            .any(|f| f.key == "region" && f.kind == ConfigFieldKind::UrlVariable)
    );
    assert!(fields.iter().any(|f| f.key == "api_key"
        && f.is_secret
        && f.is_required
        && f.kind == ConfigFieldKind::Header));

    // Missing api_key fails (region falls back to default "us-east")
    let err = resolve_server(server, &ResolveValues::new()).unwrap_err();
    assert!(
        matches!(err, Error::MissingRequiredInputs(ref k) if k == &vec!["api_key".to_string()])
    );

    let resolved = resolve_server(
        server,
        &ResolveValues::new()
            .with("region", "eu-west")
            .with("api_key", "sk-secret"),
    )
    .expect("resolved remote");
    assert_eq!(
        resolved,
        ResolvedServer::Http {
            url: "https://eu-west.acme.com/mcp".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer sk-secret".into())]),
            transport: RemoteTransportKind::StreamableHttp,
        }
    );
}

#[test]
fn resolves_pypi_and_oci_packages() {
    let pypi_json = r#"{
      "name": "io.example/sqlite",
      "description": "SQLite MCP",
      "version": "0.5.0",
      "packages": [{
        "registryType": "pypi",
        "identifier": "mcp-server-sqlite",
        "version": "0.5.0",
        "transport": { "type": "stdio" }
      }]
    }"#;
    let pypi: mcp_registry::ServerDetail = serde_json::from_str(pypi_json).unwrap();
    assert_eq!(
        resolve_server(&pypi, &ResolveValues::new()).unwrap(),
        ResolvedServer::Stdio {
            command: "uvx".into(),
            args: vec!["mcp-server-sqlite==0.5.0".into()],
            env: BTreeMap::new(),
        }
    );

    let oci_json = r#"{
      "name": "io.example/pg",
      "description": "Postgres MCP",
      "version": "1.0.0",
      "packages": [{
        "registryType": "oci",
        "identifier": "ghcr.io/example/mcp-pg",
        "version": "1.0.0",
        "transport": { "type": "stdio" },
        "environmentVariables": [{ "name": "PG_URL", "default": "postgres://localhost/db" }]
      }]
    }"#;
    let oci: mcp_registry::ServerDetail = serde_json::from_str(oci_json).unwrap();
    assert!(matches!(oci.packages[0].transport, LocalTransport::Stdio));
    assert_eq!(
        resolve_server(&oci, &ResolveValues::new()).unwrap(),
        ResolvedServer::Stdio {
            command: "docker".into(),
            args: vec![
                "run".into(),
                "-i".into(),
                "--rm".into(),
                "-e".into(),
                "PG_URL".into(),
                "ghcr.io/example/mcp-pg:1.0.0".into(),
            ],
            env: BTreeMap::from([("PG_URL".into(), "postgres://localhost/db".into())]),
        }
    );
}

#[cfg(feature = "client")]
#[test]
fn http_client_encodes_queries_paths_and_handles_404() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use mcp_registry::{ListServersParams, McpRegistryClient};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().unwrap();
    let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_paths);

    let server_thread = std::thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let req_line = req.lines().next().unwrap_or_default();
            let path = req_line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            seen_clone.lock().unwrap().push(path.clone());

            let (status, body) = if path.starts_with("/v0.1/servers?") {
                ("200 OK", REAL_V01_LIST_JSON.to_string())
            } else if path == "/v0.1/servers/io.github.example%2Ffilesystem/versions/latest" {
                let single = r#"{"server":{"name":"io.github.example/filesystem","description":"FS","version":"1.2.3"},"_meta":{}}"#;
                ("200 OK", single.to_string())
            } else {
                ("404 Not Found", r#"{"error":"not found"}"#.to_string())
            };

            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });

    let client = McpRegistryClient::with_base_url(format!("http://{addr}"));

    // 1. list_servers with search + version=latest + limit
    let page = client
        .list_servers(
            &ListServersParams::latest()
                .with_search("file system")
                .with_limit(5),
        )
        .expect("list_servers ok");
    assert_eq!(page.servers.len(), 2);

    // 2. get_latest percent-encodes slash in server name
    let entry = client
        .get_latest("io.github.example/filesystem")
        .expect("get_latest ok");
    assert_eq!(entry.server.name, "io.github.example/filesystem");

    // 3. 404 maps to Error::NotFound
    let err = client.get_latest("io.github.missing/nope").unwrap_err();
    assert!(matches!(err, Error::NotFound(_)));

    server_thread.join().unwrap();

    let paths = seen_paths.lock().unwrap();
    assert_eq!(
        paths[0],
        "/v0.1/servers?search=file%20system&limit=5&version=latest"
    );
    assert_eq!(
        paths[1],
        "/v0.1/servers/io.github.example%2Ffilesystem/versions/latest"
    );
    assert_eq!(
        paths[2],
        "/v0.1/servers/io.github.missing%2Fnope/versions/latest"
    );
}

#[test]
fn unnamed_package_arguments_after_runtime_arguments_get_their_values() {
    let server: ServerDetail = serde_json::from_value(serde_json::json!({
        "name": "io.example/files", "description": "", "version": "1.0.0",
        "packages": [{
            "registryType": "oci", "identifier": "docker.io/example/files", "version": "1.0.0",
            "transport": {"type": "stdio"},
            "runtimeArguments": [{"type": "named", "name": "--network", "value": "none"}],
            "packageArguments": [
                {"type": "positional", "description": "Folder", "isRequired": true},
                {"type": "positional", "description": "Second folder"}
            ]
        }]
    }))
    .unwrap();
    let mut values = ResolveValues::new();
    let fields = collect_option_fields(preferred_option(&server).unwrap());
    for (field, value) in fields.iter().zip(["/first", "/second"]) {
        values = values.with(field.key.clone(), value);
    }
    let Ok(ResolvedServer::Stdio { args, .. }) = resolve_server(&server, &values) else {
        panic!("expected a command for {fields:?}");
    };
    assert_eq!(
        args,
        [
            "run",
            "-i",
            "--rm",
            "--network",
            "none",
            "docker.io/example/files:1.0.0",
            "/first",
            "/second"
        ]
    );
}
