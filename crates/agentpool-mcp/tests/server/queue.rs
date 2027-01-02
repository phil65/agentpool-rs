//! Server-wide prompt queue: default limit, order, custom/broken programs, cancellation,
//! steering, nested asks, client disconnects, low memory, app viewers, pick count, and masking.

use agentpool_core::shared_server::{Overview, Wants};

use super::*;

fn write_user_script(folder: &Folder, name: &str, content: &str) {
    let dir = folder.path().join("scripts");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), content).unwrap();
}

fn limit_one_script() -> &'static str {
    r#"
export const meta = { about: "One per agent", on: "queue" }
export default function ({ waiting, running }) {
    return waiting.find((one) => !running.some((other) => other.agent === one.agent))
}
"#
}

fn task_status(client: &mut Client, task: &str) -> Value {
    client.request("tasks/get", json!({ "taskId": task }))
}

fn wait_for_status(client: &mut Client, task: &str, expected: &str) {
    let start = Instant::now();
    loop {
        let state = task_status(client, task);
        if state["statusMessage"].as_str() == Some(expected) {
            return;
        }
        assert!(
            start.elapsed() < PATIENCE,
            "expected {expected:?}, got {state}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn default_limit_is_five_per_agent_fifo_and_other_agents_run() {
    let mut client = Client::with_tasks();
    // Fill all 5 slots on `fake`.
    let mut running = Vec::new();
    for i in 0..5 {
        running.push(client.start("hang", json!({ "title": format!("r{i}") })));
    }
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 5
            && prompts
                .iter()
                .all(|p| p["session"].is_string() && p.get("queued").is_none())
    });

    // 6th and 7th on `fake` wait in FIFO order with places 1 and 2.
    let sixth = client.start("sixth", json!({}));
    let seventh = client.start("seventh", json!({}));
    let ov = client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 7
            && prompts[5]["queued"] == true
            && prompts[5]["place"] == 1
            && prompts[6]["queued"] == true
            && prompts[6]["place"] == 2
    });
    assert_eq!(ov["prompts"][5]["prompt"], "sixth");
    assert_eq!(ov["prompts"][6]["prompt"], "seventh");
    wait_for_status(&mut client, &sixth, "Queued, place 1");
    wait_for_status(&mut client, &seventh, "Queued, place 2");

    // Another agent (`other`) is unaffected by `fake`'s limit of 5.
    let (answer, _) = client.finish("hello", json!({ "agent": "other" }));
    assert_eq!(answer, "hello (prompt 1, small, edit)");

    // Releasing one slot admits `sixth` first (and `seventh` moves to place 1).
    client.request("tasks/cancel", json!({ "taskId": running[0] }));
    let sixth_state = client.wait(&sixth);
    assert_eq!(sixth_state["status"], "completed", "{sixth_state}");
    assert_eq!(
        texts(&sixth_state["result"]).0,
        "sixth (prompt 1, small, edit)"
    );

    // Once `sixth` finishes, its slot immediately admits `seventh`.
    let seventh_state = client.wait(&seventh);
    assert_eq!(seventh_state["status"], "completed", "{seventh_state}");
    assert_eq!(
        texts(&seventh_state["result"]).0,
        "seventh (prompt 1, small, edit)"
    );
}

#[test]
fn two_arriving_at_once_do_not_take_the_same_place() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let mut client = Client::start_in(&folder, can_all(), &["--alone"]);

    // Submit two hanging prompts back-to-back without waiting in between.
    let first = client.start("hang", json!({}));
    let second = client.start("hang", json!({}));

    let ov = client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2
            && prompts
                .iter()
                .filter(|p| p["session"].is_string() && p.get("queued").is_none())
                .count()
                == 1
            && prompts
                .iter()
                .filter(|p| p["queued"] == true && p["place"] == 1)
                .count()
                == 1
    });
    assert_eq!(ov["prompts"].as_array().unwrap().len(), 2);

    // Cancel the running one so the second starts.
    let running_session = ov["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p.get("queued").is_none())
        .unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    client.call(
        "cancel_prompt",
        json!({ "agent": "fake", "session": running_session }),
    );
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 1
            && prompts[0]["session"].is_string()
            && prompts[0].get("queued").is_none()
    });
    let _ = (first, second);
}

#[test]
fn cancelling_a_waiting_prompt_removes_it_and_shifts_places() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let mut client = Client::start_in(&folder, can_all(), &["--alone"]);

    let hold = client.start("hang", json!({}));
    client.overview_when(|ov| ov["prompts"][0]["session"].is_string());

    let wait1 = client.start("first-waiter", json!({}));
    let wait2 = client.start("second-waiter", json!({}));
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 3 && prompts[1]["place"] == 1 && prompts[2]["place"] == 2
    });
    wait_for_status(&mut client, &wait2, "Queued, place 2");

    // Cancel place 1; place 2 moves to place 1 and its status updates.
    client.request("tasks/cancel", json!({ "taskId": wait1 }));
    assert_eq!(client.wait(&wait1)["status"], "cancelled");
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["prompt"] == "second-waiter" && prompts[1]["place"] == 1
    });
    wait_for_status(&mut client, &wait2, "Queued, place 1");

    // Release the running prompt; wait2 starts and finishes.
    client.request("tasks/cancel", json!({ "taskId": hold }));
    let done = client.wait(&wait2);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        texts(&done["result"]).0,
        "second-waiter (prompt 1, small, edit)"
    );
}

#[test]
fn custom_program_orders_and_sees_masked_input_while_scripts_reports_precedence() {
    let folder = folder();
    // Write two user queue programs + one repo queue program. `a-priority.ts` wins alphabetically.
    write_user_script(
        &folder,
        "a-priority.ts",
        r#"
export const meta = { about: "Priority queue", on: "queue" }
export const options = { most: { type: "integer", default: 1 } }
export default function ({ waiting, running, machine }, set) {
    if (typeof machine.cpus !== "number") throw new Error("missing cpus")
    for (const p of [...waiting, ...running]) {
        if (typeof p.id !== "number" || typeof p.agent !== "string" || typeof p.seconds !== "number") {
            throw new Error("missing core fields")
        }
        if (p.prompt.includes("super-secret-token")) throw new Error("secret leaked")
    }
    for (const r of running) {
        if (typeof r.waits_for_answer !== "boolean") throw new Error("missing waits_for_answer")
    }
    if (running.length >= set.most) return
    // Prefer prompts marked urgent, else FIFO.
    return waiting.find((w) => w.prompt.startsWith("urgent") && w.model === "large") ?? waiting[0]
}
"#,
    );
    write_user_script(
        &folder,
        "z-other.ts",
        r#"
export const meta = { about: "Second queue", on: "queue" }
export default function () { throw new Error("should not run") }
"#,
    );
    let repo_scripts = folder.path().join(".agents/scripts");
    std::fs::create_dir_all(&repo_scripts).unwrap();
    std::fs::write(
        repo_scripts.join("00-repo-queue.ts"),
        r#"
export const meta = { about: "Repo queue", on: "queue" }
export default function () { throw new Error("repo must not run") }
"#,
    )
    .unwrap();

    let mut command = server(&folder);
    command
        .arg("--alone")
        .env("AGENTPOOL_MCP_TEST_MEMORY_STORE", "1");
    let mut client = Client::of(command, &folder, can_all());

    // Remember a secret in the keyring so `mask` tracks it.
    client.call(
        "set_mcp_server",
        json!({
            "name": "vault",
            "command": "example",
            "env": { "TOKEN": "super-secret-token" }
        }),
    );
    client.finish("hello", json!({ "mcp_servers": ["vault"] }));

    // Check `scripts` listing reports active queue program, default source, ignored duplicate, and repo note.
    let listed: Value =
        serde_json::from_str(&texts(&client.call("scripts", json!({ "cwd": folder.path() }))).0)
            .unwrap();
    assert_eq!(listed["queue"]["program"], "a-priority", "{listed}");
    assert_eq!(listed["queue"]["ignored"], json!(["z-other"]), "{listed}");
    assert!(
        listed["queue"]["default"]
            .as_str()
            .unwrap()
            .contains("on: \"queue\""),
        "{listed}"
    );
    let scripts = listed["scripts"].as_array().unwrap();
    let repo_entry = scripts
        .iter()
        .find(|s| s["name"] == "00-repo-queue")
        .unwrap();
    assert!(
        repo_entry["note"].as_str().unwrap().contains("do not run"),
        "{repo_entry}"
    );
    let ignored_entry = scripts.iter().find(|s| s["name"] == "z-other").unwrap();
    assert!(
        ignored_entry["note"]
            .as_str()
            .unwrap()
            .contains("a-priority"),
        "{ignored_entry}"
    );

    // Hold the single slot with a permission prompt so `waits_for_answer` is true while running.
    let hold = client.start("permission", json!({}));
    let hold_state = client.wait(&hold);
    assert_eq!(hold_state["status"], "input_required", "{hold_state}");

    // Queue a normal prompt with the secret, then an urgent one with model=large.
    let normal = client.start("normal super-secret-token", json!({}));
    let urgent = client.start("urgent job", json!({ "options": { "model": "large" } }));
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 3 && prompts[1]["queued"] == true && prompts[2]["queued"] == true
    });

    // Cancel the holder: `urgent` MUST run before `normal` (we can verify `urgent` finishes first
    // if `urgent` hangs and `normal` stays queued!).
    // Instead, finish `hold` by cancelling it and check both complete without any queue_error
    // (proving `secret leaked`, `missing cpus`, `missing waits_for_answer` never threw!).
    client.request("tasks/cancel", json!({ "taskId": hold }));
    let u_done = client.wait(&urgent);
    let n_done = client.wait(&normal);
    assert_eq!(u_done["status"], "completed", "{u_done}");
    assert_eq!(n_done["status"], "completed", "{n_done}");
    assert!(client.overview().get("queue_error").is_none());

    // Now prove priority ordering explicitly: hold slot, queue `hang` (normal) then `urgent` (`hang`),
    // release holder, and assert `urgent` gets the running slot while `normal` stays queued!
    let hold2 = client.start("hang", json!({}));
    client.overview_when(|ov| {
        ov["prompts"].as_array().unwrap().len() == 1 && ov["prompts"][0]["session"].is_string()
    });
    let _normal_hang = client.start("hang", json!({}));
    let urgent_short = client.start("urgent pick-me", json!({ "options": { "model": "large" } }));
    client.overview_when(|ov| ov["prompts"].as_array().unwrap().len() == 3);
    client.request("tasks/cancel", json!({ "taskId": hold2 }));
    // `urgent_short` must complete EVEN THOUGH `_normal_hang` arrived earlier and would hang forever!
    let state = client.wait(&urgent_short);
    assert_eq!(state["status"], "completed", "{state}");
    assert!(
        texts(&state["result"]).0.starts_with("urgent pick-me"),
        "{state}"
    );
}

#[test]
fn broken_queue_program_fails_open_and_reports_in_running_prompts_and_scripts() {
    let folder = folder();
    // 1. Runtime throw: fails open, error shown in both `running_prompts` and `scripts`.
    write_user_script(
        &folder,
        "queue.ts",
        r#"
export const meta = { about: "Throws", on: "queue" }
export default function () { throw new Error("queue exploded") }
"#,
    );
    let shared = Shared::start(&folder);
    let mut client = shared.client("one");
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();

    // Start 6 hanging prompts at once (more than default 5!) — all 6 must start because broken fails open.
    let mut tasks = Vec::new();
    for _ in 0..6 {
        tasks.push(client.start("hang", json!({})));
    }
    let ov = client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 6
            && prompts
                .iter()
                .all(|p| p["session"].is_string() && p.get("queued").is_none())
            && ov["queue_error"].is_string()
    });
    assert!(
        ov["queue_error"]
            .as_str()
            .unwrap()
            .contains("queue exploded"),
        "{ov}"
    );
    let app_ov: Overview = app.overview().unwrap();
    assert!(
        app_ov
            .queue_error
            .as_deref()
            .is_some_and(|e| e.contains("queue exploded")),
        "{app_ov:?}"
    );
    let listed: Value = serde_json::from_str(&texts(&client.call("scripts", json!({}))).0).unwrap();
    assert!(
        listed["queue"]["error"]
            .as_str()
            .unwrap()
            .contains("queue exploded"),
        "{listed}"
    );
    for t in tasks {
        client.request("tasks/cancel", json!({ "taskId": t }));
    }
    client.overview_when(|ov| ov["prompts"] == json!([]));

    // 2. Valid `on: "queue"` with invalid option default (compile/check error): fails open and
    //    reports in both `running_prompts` and `scripts`, and clears immediately when removed
    //    without anyone having to ask something first.
    write_user_script(
        &folder,
        "queue.ts",
        r#"
export const meta = { about: "Bad option", on: "queue" }
export const options = { most: { type: "integer", default: "not-a-number" } }
export default function () {}
"#,
    );
    // Changing the file immediately clears the old runtime error before any prompt runs.
    assert!(client.overview().get("queue_error").is_none());
    let (answer, _) = client.finish("hello", json!({}));
    assert!(answer.starts_with("hello"), "{answer}");
    let ov = client.overview();
    assert!(
        ov["queue_error"]
            .as_str()
            .is_some_and(|e| e.contains("Invalid option")),
        "{ov}"
    );
    let listed: Value = serde_json::from_str(&texts(&client.call("scripts", json!({}))).0).unwrap();
    assert!(
        listed["queue"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("Invalid option")),
        "{listed}"
    );

    // 3. Removing the broken file clears `queue_error` immediately without another prompt.
    std::fs::remove_file(folder.path().join("scripts/queue.ts")).unwrap();
    assert!(client.overview().get("queue_error").is_none());
    let listed: Value = serde_json::from_str(&texts(&client.call("scripts", json!({}))).0).unwrap();
    assert_eq!(listed["queue"]["program"], "default", "{listed}");
    assert!(listed["queue"].get("error").is_none(), "{listed}");

    // 4. A file whose declaration cannot be parsed or that sets `on: ["prompt", "queue"]` is
    //    left out of both triggers, reported in `scripts`, and does not break asks.
    write_user_script(
        &folder,
        "bad-syntax.ts",
        "export default function ( { broken",
    );
    write_user_script(
        &folder,
        "both.ts",
        r#"
export const meta = { about: "Both", on: ["prompt", "queue"] }
export default function () { throw new Error("must not run") }
"#,
    );
    let (answer, _) = client.finish("hello", json!({}));
    assert!(answer.starts_with("hello"), "{answer}");
    assert!(client.overview().get("queue_error").is_none());
    let listed: Value = serde_json::from_str(&texts(&client.call("scripts", json!({}))).0).unwrap();
    assert_eq!(listed["queue"]["program"], "default", "{listed}");
    let scripts = listed["scripts"].as_array().unwrap();
    assert!(scripts.iter().find(|s| s["name"] == "bad-syntax").unwrap()["error"].is_string());
    assert!(
        scripts.iter().find(|s| s["name"] == "both").unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("both")
    );
}

#[test]
fn steering_does_not_wait_while_follow_up_in_free_session_does() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let mut client = Client::start_in(&folder, can_all(), &["--alone"]);

    // Create a free session `session-1`.
    let (_, about) = client.finish("first", json!({}));
    let free_session = about.strip_prefix("session: ").unwrap().to_owned();

    // Occupy the single slot with a hanging turn in `session-2`.
    let hold = client.start("hang", json!({}));
    let ov = client.overview_when(|ov| {
        ov["prompts"].as_array().unwrap().len() == 1 && ov["prompts"][0]["session"].is_string()
    });
    let busy_session = ov["prompts"][0]["session"].as_str().unwrap().to_owned();

    // A follow-up in the FREE session (`session-1`) MUST wait in the queue.
    let follow_up = client.start("follow-up", json!({ "session": free_session }));
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["queued"] == true && prompts[1]["place"] == 1
    });

    // Steering into the RUNNING turn (`session-2`) must NOT wait — it returns immediately!
    let (steered, about) = client.finish(
        "wrap up",
        json!({ "session": busy_session, "delivery": "steer" }),
    );
    assert!(steered.contains("in the turn that runs"), "{steered}");
    assert!(about.contains("delivered: steered"), "{about}");

    // "wrap up" ends `hold`, which frees the slot and lets `follow_up` finish!
    assert_eq!(client.wait(&hold)["status"], "completed");
    let done = client.wait(&follow_up);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        texts(&done["result"]).0,
        "follow-up (prompt 2, small, edit)"
    );
}

#[test]
fn nested_asks_from_agent_mcp_hooks_and_prompt_programs_do_not_deadlock() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let shared = Shared::start(&folder);
    let mut client = shared.client("outer");
    let bin = env!("CARGO_BIN_EXE_agentpool-mcp");
    let agents_json = folder.path().join("agents.json");

    // 1. A running `fake` turn spawns a real child `agentpool-mcp` (with env cleared) and calls
    //    `ask_agent` on `fake` itself while `fake` is at its limit of 1. Must not deadlock!
    let nested_ask = json!({
        "bin": bin,
        "agents": agents_json,
        "tool": "ask_agent",
        "arguments": { "agent": "fake", "prompt": "short", "cwd": folder.path() },
    });
    let (answer, _) = client.finish(&format!("nested {nested_ask}"), json!({}));
    assert_eq!(answer, "done");

    // 2. A running `fake` turn spawns a real child `agentpool-mcp` and calls `run_script`,
    //    whose script calls `ask({ agent: "fake", prompt: "short" })`. Must not deadlock!
    let nested_script = json!({
        "bin": bin,
        "agents": agents_json,
        "tool": "run_script",
        "arguments": {
            "code": "return (await ask({ agent: 'fake', prompt: 'short' })).text",
            "cwd": folder.path(),
        },
    });
    let (answer, _) = client.finish(&format!("nested {nested_script}"), json!({}));
    assert_eq!(answer, "done");

    // 3. A hook program calling `ask({ agent: "fake", prompt: "short" })` while `fake` is at limit 1.
    write_user_script(
        &folder,
        "hook-helper.ts",
        r#"
export const meta = { about: "Hook helper" }
export default async function ({ message }) {
    const reply = await ask({ agent: "fake", prompt: "short" })
    message.params.prompt[0].text = reply.text
    return { message }
}
"#,
    );
    client.call(
        "set_hook",
        json!({
            "hook": {
                "id": "nested-hook",
                "program": "hook-helper",
                "wait": true,
                "when": r#".agent.id == "fake" and .message.method == "session/prompt" and .message.params.prompt[0].text == "trigger-hook""#,
            }
        }),
    );
    let (answer, _) = client.finish("trigger-hook", json!({}));
    assert_eq!(answer, "done (prompt 1, small, edit)");

    // 4. A prompt program calling `ask({ agent: "fake", prompt: "short" })` while another `fake`
    //    prompt holds the single slot. Must not deadlock!
    write_user_script(
        &folder,
        "prompt-helper.ts",
        r#"
export const meta = { about: "Prompt helper", on: "prompt" }
export default async function (request) {
    if (request.prompt !== "via-prompt-program") return
    const reply = await ask({ agent: "fake", prompt: "short" })
    request.prompt = "got-" + reply.text
    return request
}
"#,
    );
    let hold = client.start("hang", json!({}));
    client.overview_when(|ov| ov["prompts"][0]["session"].is_string());
    // Start the prompt whose prompt program asks `fake`: the prompt program's nested ask runs
    // immediately (bypassing the queue), and then the outer prompt itself queues at place 1.
    let outer = client.start("via-prompt-program", json!({}));
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["prompt"] == "got-done" && prompts[1]["queued"] == true
    });
    client.request("tasks/cancel", json!({ "taskId": hold }));
    let done = client.wait(&outer);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(texts(&done["result"]).0, "got-done (prompt 1, small, edit)");
}

#[test]
fn a_client_that_leaves_frees_its_running_and_queued_places() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let shared = Shared::start(&folder);
    let mut one = shared.client("one");
    let mut two = shared.client("two");
    let mut three = shared.client("three");

    one.start("hang", json!({}));
    three.overview_when(|ov| {
        ov["prompts"].as_array().unwrap().len() == 1 && ov["prompts"][0]["session"].is_string()
    });

    two.start("from-two", json!({}));
    three.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["client"] == "two" && prompts[1]["place"] == 1
    });

    let three_task = three.start("from-three", json!({}));
    three.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 3 && prompts[2]["client"] == "three" && prompts[2]["place"] == 2
    });

    // Client two leaves: its queued prompt is removed and three shifts to place 1.
    drop(two);
    three.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["client"] == "three" && prompts[1]["place"] == 1
    });

    // Client one leaves: its running prompt is cancelled, freeing the slot for three!
    drop(one);
    let done = three.wait(&three_task);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        texts(&done["result"]).0,
        "from-three (prompt 1, small, edit)"
    );
}

#[test]
fn low_memory_holds_extra_prompts_until_memory_recovers() {
    let folder = folder();
    let machine_file = folder.path().join("machine.json");
    // Only 5% memory available (< 10% threshold in default queue.ts).
    std::fs::write(
        &machine_file,
        json!({ "cpus": 4, "memory": { "total": 10_000_000_000u64, "available": 500_000_000u64 } })
            .to_string(),
    )
    .unwrap();

    let mut command = server(&folder);
    command
        .arg("--alone")
        .env("AGENTPOOL_MCP_TEST_MACHINE", &machine_file);
    let mut client = Client::of(command, &folder, can_all());

    // First prompt starts even under low memory (one after the other).
    let first = client.start("hang", json!({}));
    client.overview_when(|ov| ov["prompts"][0]["session"].is_string());

    // Second prompt waits even though the default per-agent limit is 5 (and even on another agent!).
    let second = client.start("after-memory", json!({ "agent": "other" }));
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["queued"] == true && prompts[1]["place"] == 1
    });

    // Memory recovers -> periodic recheck wakes and starts `second` without `first` ending!
    std::fs::write(
        &machine_file,
        json!({ "cpus": 4, "memory": { "total": 10_000_000_000u64, "available": 5_000_000_000u64 } })
            .to_string(),
    )
    .unwrap();
    let done = client.wait(&second);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        texts(&done["result"]).0,
        "after-memory (prompt 1, small, edit)"
    );
    client.request("tasks/cancel", json!({ "taskId": first }));
}

#[test]
fn app_viewer_prompt_bypasses_queue_and_pick_count_and_failed_start_work() {
    let folder = folder();
    // Limit 1 total across ALL agents so we can test failed start + pick count + viewer bypass cleanly.
    write_user_script(
        &folder,
        "queue.ts",
        r#"
export const meta = { about: "One total", on: "queue" }
export default function ({ waiting, running }) {
    if (running.length >= 1) return
    return waiting[0]
}
"#,
    );
    let shared = Shared::start(&folder);
    let mut client = shared.client("cli");

    // 1. A failed start (`broken` agent) frees its place so the waiting `fake` prompt runs.
    let fail_task = client.start("hello", json!({ "agent": "broken" }));
    let ok_task = client.start("after-broken", json!({}));
    assert_eq!(client.wait(&fail_task)["result"]["isError"], true);
    let ok_done = client.wait(&ok_task);
    assert_eq!(ok_done["status"], "completed", "{ok_done}");
    assert_eq!(
        texts(&ok_done["result"]).0,
        "after-broken (prompt 1, small, edit)"
    );

    // 2. Person typing in the app (`viewed`) bypasses the queue even when limit is 1.
    let (_, about) = client.finish("seed", json!({}));
    let free_session = about.strip_prefix("session: ").unwrap().to_owned();
    let hold = client.start("hang", json!({}));
    client.overview_when(|ov| {
        ov["prompts"].as_array().unwrap().len() == 1 && ov["prompts"][0]["session"].is_string()
    });
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();
    let mut stream = app.connect_for(Wants::Agent("fake".into())).unwrap();
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let mut send = |id: u64, method: &str, params: Value| {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stream, "{req}").unwrap();
        stream.flush().unwrap();
        loop {
            let line = lines.next().unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == id {
                return msg;
            }
        }
    };
    send(
        1,
        "initialize",
        json!({ "protocolVersion": 2, "info": { "name": "agentpool-rs", "version": "1" }, "capabilities": {} }),
    );
    let resumed = send(
        2,
        "session/resume",
        json!({ "sessionId": free_session, "cwd": "/", "replayFrom": { "type": "start" } }),
    );
    assert!(resumed.get("error").is_none(), "{resumed}");
    let reply = send(
        3,
        "session/prompt",
        json!({
            "sessionId": free_session,
            "prompt": [{ "type": "text", "text": "typed-by-person" }],
        }),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    client.request("tasks/cancel", json!({ "taskId": hold }));
    client.overview_when(|ov| ov["prompts"] == json!([]));

    // 3. `pick` with `count: 2`: each prompt takes its own place (with limit 1, one runs and one queues).
    let pick = json!({
        "agent": null,
        "pick": { "best": "coding_agent", "agents": ["fake", "other"], "count": 2, "same_vendor": true },
    });
    let pair = client.start("hang", pick);
    let ov = client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2
            && prompts
                .iter()
                .filter(|p| p["session"].is_string() && p.get("queued").is_none())
                .count()
                == 1
            && prompts
                .iter()
                .filter(|p| p["queued"] == true && p["place"] == 1)
                .count()
                == 1
    });
    assert_eq!(ov["prompts"].as_array().unwrap().len(), 2);
    client.request("tasks/cancel", json!({ "taskId": pair }));
    client.overview_when(|ov| ov["prompts"] == json!([]));
}

#[test]
fn script_ending_and_server_stopping_release_waiting_prompts() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let mut shared = Shared::start(&folder);
    let mut client = shared.client("cli");

    let hold = client.start("hang", json!({}));
    client.overview_when(|ov| ov["prompts"][0]["session"].is_string());

    // 1. A script starts an ask without awaiting it and returns immediately: the waiting prompt
    //    must be cancelled and removed when the script ends.
    let script_task = client.call(
        "run_script",
        json!({
            "code": "ask({ agent: 'fake', prompt: 'from-ending-script' }); await sleep(150); return 'left'",
            "cwd": folder.path(),
        }),
    );
    let script_id = script_task["taskId"].as_str().unwrap().to_owned();
    let done = client.wait(&script_id);
    assert_eq!(done["status"], "completed", "{done}");
    client.overview_when(|ov| ov["prompts"].as_array().unwrap().len() == 1);

    // 2. A waiting prompt does not block the shared server from shutting down cleanly.
    let _waiter = client.start("still-waiting", json!({}));
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["queued"] == true
    });
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();
    app.stop().unwrap();
    shared.end();
    let _ = hold;
}

#[test]
fn bypassed_prompt_passes_follow_up_waiting_for_place() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let shared = Shared::start(&folder);
    let mut client = shared.client("cli");

    // Seed free `session-1`.
    let (_, about) = client.finish("seed", json!({}));
    let free_session = about.strip_prefix("session: ").unwrap().to_owned();

    // Hold the single slot with `session-2`.
    let hold = client.start("hang", json!({}));
    client.overview_when(|ov| {
        ov["prompts"].as_array().unwrap().len() == 1 && ov["prompts"][0]["session"].is_string()
    });

    // Queue an ordinary follow-up on `session-1`: it reserves `session-1` while waiting for a place.
    let follow_up = client.start(
        "queued-follow-up",
        json!({ "session": free_session, "delivery": "queue" }),
    );
    client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["queued"] == true && prompts[1]["place"] == 1
    });
    // Another one waits for the first, and so for the same place.
    let second = client.start(
        "second-follow-up",
        json!({ "session": free_session, "delivery": "queue" }),
    );
    client.overview_when(|ov| ov["prompts"][2]["queued"] == true);

    // A person typing in the app (`viewed`) into `session-1` must pass both instead of hanging
    // behind them.
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();
    let mut stream = app.connect_for(Wants::Agent("fake".into())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let mut send = |id: u64, method: &str, params: Value| {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stream, "{req}").unwrap();
        stream.flush().unwrap();
        loop {
            let line = lines
                .next()
                .expect("eof")
                .expect("timed out waiting for bypassed viewer prompt");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == id {
                return msg;
            }
        }
    };
    send(
        1,
        "initialize",
        json!({ "protocolVersion": 2, "info": { "name": "agentpool-rs", "version": "1" }, "capabilities": {} }),
    );
    let resumed = send(
        2,
        "session/resume",
        json!({ "sessionId": free_session, "cwd": "/", "replayFrom": { "type": "start" } }),
    );
    assert!(resumed.get("error").is_none(), "{resumed}");
    let reply = send(
        3,
        "session/prompt",
        json!({
            "sessionId": free_session,
            "prompt": [{ "type": "text", "text": "viewer-bypass" }],
        }),
    );
    assert!(reply.get("error").is_none(), "{reply}");

    // Release `hold`: the queued follow-up now runs and completes.
    client.request("tasks/cancel", json!({ "taskId": hold }));
    let done = client.wait(&follow_up);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        texts(&done["result"]).0,
        "queued-follow-up (prompt 3, small, edit)"
    );
    let done = client.wait(&second);
    assert_eq!(
        texts(&done["result"]).0,
        "second-follow-up (prompt 4, small, edit)"
    );
}

#[test]
fn ask_in_on_question_does_not_deadlock() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    write_user_script(
        &folder,
        "q-helper.ts",
        r#"
export const meta = { about: "Helper called from onQuestion" }
export default async function () {
    return (await ask({ agent: "fake", prompt: "hello" })).text
}
"#,
    );
    let mut client = Client::start_in(&folder, can_all(), &["--alone"]);

    let code = r#"
        const direct = await ask({
            agent: "fake",
            prompt: "permission",
            onQuestion: async () => (await ask({ agent: "fake", prompt: "hello" })).text.startsWith("hello"),
        })
        const viaChild = await ask({
            agent: "fake",
            prompt: "permission",
            onQuestion: async () => (await run("q-helper")).startsWith("hello"),
        })
        return [direct.text, viaChild.text]
    "#;
    let task = client.call("run_script", json!({ "code": code, "cwd": folder.path() }));
    let task_id = task["taskId"].as_str().unwrap().to_owned();
    let state = client.wait(&task_id);
    assert_eq!(state["status"], "completed", "{state}");
    assert_eq!(
        texts(&state["result"]).0,
        r#"["permission: yes","permission: yes"]"#
    );
}

#[test]
fn follow_ups_after_idle_and_profile_change_work_without_deadlock() {
    let folder = folder();
    write_user_script(&folder, "queue.ts", limit_one_script());
    let mut client = Client::start_in(&folder, can_all(), &["--alone", "--idle", "0.2"]);

    let (_, about) = client.finish("seed", json!({}));
    let session = about.strip_prefix("session: ").unwrap().to_owned();
    client.wait_for_end_of_agents();

    // Two concurrent follow-ups for the same session while the agent process is down:
    // both get the agent first and acquire session before place in one consistent order.
    let first = client.start("one", json!({ "session": session, "delivery": "queue" }));
    let second = client.start("two", json!({ "session": session, "delivery": "queue" }));
    let first_done = client.wait(&first);
    let second_done = client.wait(&second);
    assert_eq!(first_done["status"], "completed", "{first_done}");
    assert_eq!(second_done["status"], "completed", "{second_done}");

    // Changing the profile of a running agent must still be noticed on a follow-up.
    let (before_pid, _) = client.finish("pid", json!({ "session": session }));
    let profiles_path = folder.path().join("agents.json");
    let mut profiles: Value =
        serde_json::from_str(&std::fs::read_to_string(&profiles_path).unwrap()).unwrap();
    let fake = profiles["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|a| a["id"] == "fake")
        .unwrap();
    fake["name"] = json!("The renamed fake");
    std::fs::write(&profiles_path, profiles.to_string()).unwrap();
    let (after_pid, _) = client.finish("pid", json!({ "session": session }));
    assert_ne!(
        before_pid, after_pid,
        "profile change was ignored on follow-up"
    );
}

#[test]
fn cancel_prompt_by_id_cancels_queued_card_without_touching_running_turn() {
    let folder = folder();
    let shared = Shared::start(&folder);
    let mut client = shared.client("cli");
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();

    // Start a running turn and a queued follow-up in the SAME session.
    let hold = client.start("hang", json!({}));
    let ov = client.overview_when(|ov| ov["prompts"][0]["session"].is_string());
    let session = ov["prompts"][0]["session"].as_str().unwrap().to_owned();
    let queued = client.start(
        "wait-behind",
        json!({ "session": session, "delivery": "queue" }),
    );
    let ov = client.overview_when(|ov| {
        let prompts = ov["prompts"].as_array().unwrap();
        prompts.len() == 2 && prompts[1]["queued"] == true
    });
    let queued_id = ov["prompts"][1]["id"].as_u64().unwrap();
    let running_id = ov["prompts"][0]["id"].as_u64().unwrap();
    assert_ne!(running_id, queued_id);

    // App cancels the queued card by ID: the queued prompt cancels and the running turn stays!
    let app_ov = app.overview().unwrap();
    assert_eq!(app_ov.prompts[1].id, Some(queued_id));
    app.cancel_prompt(queued_id).unwrap();

    let queued_state = client.wait(&queued);
    assert_eq!(queued_state["result"]["isError"], true, "{queued_state}");
    let after = client.overview();
    assert_eq!(after["prompts"].as_array().unwrap().len(), 1, "{after}");
    assert_eq!(after["prompts"][0]["id"], running_id);

    // Cancelling the running one by ID also works.
    let reply = client.call("cancel_prompt", json!({ "id": running_id }));
    assert!(texts(&reply).0.contains("Cancelled prompt"), "{reply}");
    assert_eq!(client.wait(&hold)["result"]["isError"], true);
}

#[test]
fn queue_program_sees_waits_for_answer_for_app_open_question() {
    let folder = folder();
    // Allow a second prompt only when the running prompt is waiting for an answer.
    write_user_script(
        &folder,
        "queue.ts",
        r#"
export const meta = { about: "Run another when one waits for an answer", on: "queue" }
export default function ({ waiting, running }) {
    if (running.length === 0) return waiting[0]
    if (running.every((r) => r.waits_for_answer)) return waiting[0]
}
"#,
    );
    let shared = Shared::start(&folder);
    // Keep the app session list open so unanswered questions from a non-eliciting client stay
    // open in the lobby instead of being refused immediately.
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();
    std::thread::spawn(move || {
        let _ = app.follow_sessions(|_| true);
    });
    std::thread::sleep(Duration::from_millis(100));
    // Client WITHOUT elicitation capability: leaves the permission question open in the app!
    let mut mute = Client::start_in(
        &folder,
        json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } }),
        &[],
    );
    let _perm = mute.start("permission", json!({}));
    mute.overview_when(|ov| ov["prompts"][0]["waits_for_answer"] == true);

    // Because the queue program sees `waits_for_answer: true` from the app lobby too, a second
    // prompt starts and finishes immediately instead of waiting forever.
    let (answer, _) = mute.finish("hello", json!({}));
    assert_eq!(answer, "hello (prompt 1, small, edit)");
}
