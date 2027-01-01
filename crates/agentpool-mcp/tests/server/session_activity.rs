use super::*;

fn read(client: &mut Client, more: Value) -> Value {
    let mut args = json!({"session":"session-1"});
    args.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    let result = client.call("session_activity", args);
    assert_eq!(result["isError"], false, "{result}");
    let text = texts(&result).0;
    let view: Value = serde_json::from_str(&text).unwrap();
    if let Some(calls) = view["calls"].as_array() {
        assert_eq!(text.lines().count(), calls.len() + 2);
    }
    view
}

#[test]
fn poll_a_live_prompt_and_check_it_afterwards() {
    let mut client = Client::with_tasks();
    let task = client.start("activity", json!({}));
    client.overview_when(|overview| overview["prompts"][0]["session"] == "session-1");
    let start = Instant::now();
    let live = loop {
        let view = read(&mut client, json!({}));
        if view["answer"] == "Checking." {
            break view;
        }
        assert!(start.elapsed() < PATIENCE, "{view}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        live,
        json!({
            "mark":live["mark"], "state":"running", "answer":"Checking.",
            "plans":[{"id":"work","items":[{"text":"Test","status":"in_progress"}]}],
            "files_changed":["/a.txt"], "terminals":[{"id":"term","command":"cargo check"}],
            "usage":{"total":1300,"new_input":200,"output":100,"cache_read":1000},
            "calls":[
                {"call":"edit","title":"Edit a.txt","status":"completed","input":{"path":"/a.txt"}},
                {"call":"check","title":"Check","status":"running","input":{"command":"cargo check"}}
            ]
        })
    );
    let since = json!({"since":live["mark"]});
    assert_eq!(
        read(&mut client, since.clone()),
        json!({"mark":live["mark"]})
    );
    client.finish(
        "finish check",
        json!({"session":"session-1","delivery":"steer"}),
    );
    assert_eq!(client.wait(&task)["status"], "completed");
    let delta = read(&mut client, since.clone());
    assert_eq!(delta["state"], "ended");
    assert_eq!(delta["answer"], "Heard: finish check. ");
    assert_eq!(delta["calls"].as_array().unwrap().len(), 1);
    assert_eq!(delta["calls"][0]["status"], "completed");
    assert_eq!(delta.get("plans"), Some(&Value::Null));
    assert_eq!(delta.get("terminals"), Some(&Value::Null));
    assert!(delta.get("usage").is_none() && delta.get("files_changed").is_none());
    // Marks are independent of who read the session, and reusable.
    assert_eq!(read(&mut client, since), delta);
    assert_eq!(
        read(&mut client, json!({}))["calls"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let call = read(&mut client, json!({"call":"check"}));
    assert_eq!(call["input"]["command"], "cargo check");
    assert_eq!(call["output"]["ok"], true);

    client.finish("short", json!({"session":"session-1"}));
    let next = read(&mut client, json!({"since":delta["mark"]}));
    assert_eq!(
        next,
        json!({"answer":"done","state":"ended","mark":next["mark"]})
    );
}

#[test]
fn a_question_without_a_session_id_still_belongs_to_the_prompt() {
    let mut client = Client::with_tasks();
    let task = client.start("form", json!({}));
    let state = client.wait(&task);
    assert_eq!(state["status"], "input_required");
    let waiting = read(&mut client, json!({}));
    assert_eq!(waiting["state"], "waiting");
    assert!(waiting["question"].as_str().unwrap().contains("Which one?"));
    let key = state["inputRequests"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap();
    client.request(
        "tasks/update",
        json!({
            "taskId":task, "inputResponses":{key:{"action":"accept","content":{"name":"Sam"}}}
        }),
    );
    client.wait(&task);
    let done = read(&mut client, json!({"since":waiting["mark"]}));
    assert_eq!(done["state"], "ended");
    assert_eq!(done.get("question"), Some(&Value::Null));
}

#[test]
fn long_turns_show_the_tail_and_detail_pages_reassemble() {
    let mut client = Client::with_tasks();
    client.finish("long activity", json!({}));
    let view = read(&mut client, json!({}));
    assert_eq!(view["answer"], format!("{}end", "é".repeat(1497)));
    assert_eq!(view["earlier_calls_omitted"], 3);
    assert!(view.get("files_changed").is_none());
    let calls = view["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 50);
    assert_eq!(calls[0]["call"], "read-3");
    assert_eq!(calls[48]["error"], r#"{"error":"no file"}"#);
    for field in ["input", "error"] {
        let cut = calls[49][field].as_str().unwrap();
        assert!(cut.contains("… (") && cut.ends_with(" bytes)"));
    }
    let mut args = json!({"call":"large"});
    let mut data = String::new();
    loop {
        let page = read(&mut client, args.clone());
        assert_eq!(page["offset"], data.len());
        let part = page["part"].as_str().unwrap();
        assert!(!part.is_empty() && part.len() <= 32000);
        data.push_str(part);
        let Some(next) = page.get("next_offset") else {
            break;
        };
        args["offset"] = next.clone();
    }
    let detail: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(detail["input"]["content"], "あ".repeat(15000));
    assert_eq!(detail["output"], "😅".repeat(10000));
}

#[test]
fn session_ids_can_collide_and_expire() {
    let mut client = Client::with_tasks();
    for agent in ["fake", "other"] {
        client.finish(agent, json!({"agent":agent}));
    }
    let args = json!({"session":"session-1"});
    let ambiguous = client.call("session_activity", args.clone());
    assert!(texts(&ambiguous).0.contains("Give the `agent`"));
    let view = read(&mut client, json!({"agent":"The fake"}));
    assert!(view["answer"].as_str().unwrap().starts_with("fake "));
    for more in [
        json!({"since":view["mark"]}),
        json!({"call":"absent"}),
        json!({"offset":2}),
    ] {
        let mut args = more;
        args["agent"] = json!("other");
        args["session"] = json!("session-1");
        assert_eq!(client.call("session_activity", args)["isError"], true);
    }
    let mut idle = Client::with_idle("0.1");
    idle.finish("hello", json!({}));
    idle.wait_for_end_of_agents();
    let gone = idle.call("session_activity", args);
    let error = texts(&gone).0;
    assert!(error.contains("past_sessions") && error.contains(r#"{"id":"session-1"}"#));
    assert_eq!(idle.overview()["agents"], json!([]));
}
