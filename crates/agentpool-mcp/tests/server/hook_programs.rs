//! Saved programs on a real connection to the fake agent.
use super::*;

const PROMPT: &str = r#".agent.id == "fake" and .message.method == "session/prompt""#;

fn installed(code: &str, when: &str, wait: bool, timeout: f64) -> Client {
    let mut client = saved_client();
    std::fs::write(client.folder.path().join("scripts/check.ts"), code).unwrap();
    let mut hook = json!({"id":"check", "program":"check", "when":when, "timeout":timeout});
    if wait {
        hook["wait"] = json!(true);
    }
    assert_eq!(client.set_hook(hook.clone()), "Added the hook `check`.");
    assert_eq!(client.json("hooks", json!({}))["hooks"][0]["hook"], hook);
    client
}

#[test]
fn denies_and_can_be_tried_without_running() {
    let mut client = installed(
        "export default () => ({decision:'deny', reason:'no'})",
        ASKS,
        true,
        10.0,
    );
    let trial = client.json(
        "try_hook",
        json!({
            "when": ASKS, "program":"check",
            "input":{"message":{"method":"session/request_permission"}}
        }),
    );
    assert_eq!(trial["fires"], json!({"match":true,"program":"check"}));
    assert!(client.overview().get("scripts").is_none());
    assert_eq!(client.finish("permission", json!({})).0, "permission: no");
    let tried = client.json(
        "try_hook",
        json!({"when":ASKS, "program":"check", "agent":"fake"}),
    );
    assert_eq!(tried["last"][0]["program"], "check");
    assert_eq!(client.overview()["scripts"].as_array().unwrap().len(), 1);
}

#[test]
fn changes_the_message_with_the_whole_input_and_only_user_programs() {
    let mut client = installed(
        r#"
        export const input = {unused: {type:"number"}}
        export const options = {suffix: {type:"string", default:"!"}}
        export default async function({message, match, session, from, agent}) {
            if (session.cwd !== cwd || from !== "client" || !match || agent.id !== "fake") throw Error("missing input")
            message.params.prompt[0].text += await run("suffix") + set.suffix
            return {message}
        }
    "#,
        PROMPT,
        true,
        10.0,
    );
    let home = client.folder.path();
    std::fs::write(
        home.join("scripts/suffix.js"),
        "export default () => ' there'",
    )
    .unwrap();
    for file in ["check.ts", "suffix.ts"] {
        std::fs::write(
            home.join(".agents/scripts").join(file),
            "export default () => 'repo'",
        )
        .unwrap();
    }
    let (answer, _) = client.finish("hello", json!({}));
    assert_eq!(answer, "hello there! (prompt 1, small, edit)");
}

#[test]
fn thrown_errors_fail_the_hook_without_copying_input_to_hook_history() {
    let mut client = installed(
        "export default ({message}) => { throw Error(message.params.prompt[0].text) }",
        PROMPT,
        true,
        10.0,
    );
    assert!(
        client
            .finish("private", json!({}))
            .0
            .starts_with("private ")
    );
    let hooks = client.json("hooks", json!({}));
    let outcome = &hooks["hooks"][0]["last_runs"][0]["outcome"];
    assert!(outcome.as_str().unwrap().contains("failed"), "{hooks}");
    assert!(!hooks.to_string().contains("private"));
    assert_eq!(client.overview()["scripts"][0]["state"], "failed");
}

#[test]
fn timeout_cancels_the_program_and_releases_the_message() {
    let mut client = installed(
        "export default async () => await sleep(60000)",
        PROMPT,
        true,
        1.0,
    );
    assert!(client.finish("hello", json!({})).0.starts_with("hello "));
    let hooks = client.json("hooks", json!({}));
    assert_eq!(
        hooks["hooks"][0]["last_runs"][0]["outcome"],
        "was killed after 1s"
    );
    client.script_when(|script| script["state"] == "cancelled");
}

#[test]
fn cancelling_the_held_turn_drops_the_program() {
    let mut client = installed(
        "export default async () => await sleep(60000)",
        ASKS,
        true,
        60.0,
    );
    let task = client.start("permission", json!({}));
    client.script_when(|script| script["waits_for"] == json!(["sleep(60000)"]));
    client.request("tasks/cancel", json!({"taskId":task}));
    client.script_when(|script| script["state"] == "cancelled");
}

#[test]
fn a_background_program_can_be_seen_and_cancelled() {
    let mut client = installed(
        "export default async () => await sleep(60000)",
        PROMPT,
        false,
        60.0,
    );
    assert!(client.finish("hello", json!({})).0.starts_with("hello "));
    let script = client.script_when(|script| script["state"] == "running");
    assert_eq!(script["name"], "check");
    client.call("cancel_prompt", json!({"script":script["id"]}));
    client.script_when(|script| script["state"] == "cancelled");
}

#[test]
fn questions_from_an_agent_are_cancelled_without_a_client() {
    let mut client = installed(
        r#"
        export default async function({message}) {
            const answer = await ask({agent:"other", prompt:"permission"})
            message.params.prompt[0].text = answer.text
            return {message}
        }
    "#,
        PROMPT,
        true,
        10.0,
    );
    // The fake agent prints this for a cancelled permission (no selected option).
    assert_eq!(
        client.finish("hello", json!({})).0,
        "answer: null (prompt 1, small, edit)"
    );
}

#[test]
fn the_program_answers_the_questions_of_its_agents_itself() {
    let mut client = installed(
        r#"
        export default async function({message}) {
            const answer = await ask({agent:"other", prompt:"permission", onQuestion: () => true})
            message.params.prompt[0].text = answer.text
            return {message}
        }
    "#,
        PROMPT,
        true,
        10.0,
    );
    assert_eq!(
        client.finish("hello", json!({})).0,
        "permission: yes (prompt 1, small, edit)"
    );
}

#[test]
fn a_hook_trace_has_the_file_as_written_and_its_origin() {
    let source = "export default ({session}) => { show(session.id); return {} }";
    let mut client = installed(source, PROMPT, true, 10.0);
    assert!(client.finish("hello", json!({})).0.starts_with("hello "));
    let id = client.overview()["scripts"][0]["id"].clone();
    let trace = client.json("script_trace", json!({"id":id}));
    assert_eq!(trace["source"], source);
    assert_eq!(trace["entries"][0]["name"], "visit");
    let shown = &trace["entries"][1];
    assert_eq!(shown["name"], "show");
    assert_eq!(shown["data"], "session-1");
    assert_eq!(shown["column"], source.find("show").unwrap() + 1);
    assert_eq!(shown["parent"], 1);
    assert_eq!(
        trace["origin"],
        json!({"script":id,"session":"session-1","hook":"check"})
    );
}
