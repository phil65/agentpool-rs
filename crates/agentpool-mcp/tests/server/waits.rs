//! Server waits as seen by MCP clients, including clients without task support.

use super::*;

fn start(client: &mut Client, request: Value) -> String {
    let created = client.call("wait_for", request);
    assert_eq!(created["resultType"], "task", "{created}");
    created["taskId"].as_str().unwrap().to_owned()
}

fn answer(client: &mut Client, task: &str) -> Value {
    let state = client.wait(task);
    assert_eq!(state["result"]["isError"], false, "{state}");
    serde_json::from_str(&texts(&state["result"]).0).unwrap()
}

#[test]
fn the_file_appears_after_the_client_is_gone() {
    let shared = Shared::start(&folder());
    let path = shared.folder.path().join("signal");
    let mut one = shared.client("one");
    start(
        &mut one,
        json!({"file":{"path":path},"timeout":30000,"label":"output"}),
    );
    drop(one);

    let mut two = shared.client("two");
    let listed = two.overview_when(|v| v["waits"][0]["last"]["file"]["exists"] == false);
    let entry = &listed["waits"][0];
    assert_eq!(entry["client"], "one");
    assert_eq!(entry["label"], "output");
    assert_eq!(entry["sources"]["file"]["path"], json!(path));
    assert!(entry["since"].as_str() < entry["deadline"].as_str());
    std::fs::write(&path, "ready").unwrap();
    two.overview_when(|v| v["waits"][0]["state"] == "matched");
    two.capabilities = json!({});
    let result = two.json("wait_for", json!({"id":entry["id"]}));
    assert_eq!(
        result,
        json!({
            "state":"matched", "source":"file", "id":entry["id"], "since":entry["since"],
            "data":{"path":path, "exists":true}
        })
    );
}

#[test]
fn a_line_appended_in_two_parts_wins_the_race() {
    let mut client = Client::with_tasks();
    let path = client.folder.path().join("build.log");
    std::fs::write(&path, "start\nnext\nrea").unwrap();
    let task = start(
        &mut client,
        json!({
            "file":{"path":path, "contains":"^ready [0-9]+$"},
            "process":{"pid":std::process::id()}, "timeout":30000
        }),
    );
    client.overview_when(|v| {
        v["waits"][0]["last"]["file"]["lines"] == 2
            && v["waits"][0]["last"]["process"]["running"] == true
    });
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    log.write_all(b"dy 42\r\n").unwrap();
    let result = answer(&mut client, &task);
    assert_eq!(result["source"], "file");
    assert_eq!(
        result["data"],
        json!({"path":path, "line":"ready 42", "number":3})
    );
}

#[cfg(unix)]
#[test]
fn a_process_exits_then_a_second_wait_finds_it_already_gone() {
    let mut client = Client::with_tasks();
    let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
    let request = json!({"process":{"pid":child.id()}, "timeout":30000});
    let task = start(&mut client, request.clone());
    client.overview_when(|v| v["waits"][0]["last"]["process"]["running"] == true);
    child.wait().unwrap();
    let result = answer(&mut client, &task);
    assert_eq!(result["source"], "process");
    assert_eq!(
        result["data"],
        json!({"pid":child.id(), "already_gone":false})
    );
    client.capabilities = json!({});
    assert_eq!(
        client.json("wait_for", request)["data"]["already_gone"],
        true
    );
}

#[test]
fn a_second_client_joins_and_cancels_the_wait_for_both() {
    let shared = Shared::start(&folder());
    let (mut one, mut two) = (shared.client("one"), shared.client("two"));
    let task = start(
        &mut one,
        json!({"process":{"pid":std::process::id()}, "timeout":30000}),
    );
    let listed = two.overview_when(|v| v["waits"][0]["last"]["process"]["running"] == true);
    let id = &listed["waits"][0]["id"];
    let joined = start(&mut two, json!({"id":id}));
    assert_eq!(
        two.call("cancel_prompt", json!({"wait":id}))["isError"],
        false
    );
    let result = answer(&mut one, &task);
    assert_eq!(result, answer(&mut two, &joined));
    assert_eq!(result["state"], "cancelled");
    assert_eq!(result["by"], "two");
    assert_eq!(result["id"], *id);
    assert_eq!(
        two.call("cancel_prompt", json!({"wait":id}))["isError"],
        true
    );
}

#[test]
fn timeout_is_a_result_with_the_last_observation() {
    let mut client = Client::new(json!({}));
    let path = client.folder.path().join("absent");
    let result = client.call("wait_for", json!({"file":{"path":path},"timeout":500}));
    assert_eq!(result["isError"], false, "{result}");
    let result: Value = serde_json::from_str(&texts(&result).0).unwrap();
    assert_eq!(result["state"], "timeout");
    assert_eq!(result["last"]["file"]["exists"], false);
    assert_eq!(result, client.json("wait_for", json!({"id":result["id"]})));
}

#[test]
fn invalid_requests_never_start_waits() {
    let mut client = Client::with_tasks();
    for request in [
        json!({"timeout":1}),
        json!({"file":{"path":"x"}}),
        json!({"timeout":1,"id":"old"}),
        json!({"process":{"pid":1},"timeout":0}),
        json!({"timeout":1,"file":{"path":"/tmp/log","contains":"["}}),
        json!({"timeout":1,"ci":{"repo":"x/y","pr":1,"run":2}}),
    ] {
        let result = client.call("wait_for", request);
        assert_eq!(result["isError"], true, "{result}");
    }
    assert!(client.overview().get("waits").is_none());
}
