//! Automatic programs around ask_agent, using the real server and fake agents.
use super::*;

fn install(client: &Client, name: &str, body: &str) {
    let source = format!("export const meta = {{about:'Route', on:'prompt'}}\n{body}");
    std::fs::write(client.folder.path().join("scripts").join(name), source).unwrap();
}

#[test]
fn routes_before_validation_with_the_whole_request_and_option_defaults() {
    let mut client = saved_client();
    install(
        &client,
        "route.ts",
        r#"
        export const input = {unused: {type:"number"}}
        export const options = {model:{type:"string", default:"large"}}
        export default function(request) {
            if (request.cwd !== cwd || request.prompt !== "hello" || request.title !== null ||
                request.files !== undefined || request.options !== undefined) throw Error("wrong fields")
            request.agent = "fake"
            request.options = {model:set.model}
            return request
        }
    "#,
    );
    let task = client.start("hello", json!({"agent":"nobody","title":null}));
    let state = client.wait(&task);
    let (answer, about) = texts(&state["result"]);
    assert_eq!(answer, "hello (prompt 1, large, edit)");
    assert!(
        about.ends_with("changed by route: agent, options"),
        "{about}"
    );
    let script = client.overview()["scripts"][0].clone();
    assert_eq!(script["name"], "route");
    let trace = client.json("script_trace", json!({"id":script["id"]}));
    assert_eq!(trace["origin"], script["origin"]);
    assert_eq!(
        trace["origin"]["prompt"],
        json!({"client":"test","task":task})
    );
}

#[test]
fn no_return_or_null_keeps_the_request_even_after_a_local_edit() {
    let mut client = saved_client();
    install(
        &client,
        "first.js",
        "export default request => { request.prompt = 'ignored' }",
    );
    install(&client, "second.ts", "export default () => null");
    let (text, about) = client.finish("hello", json!({}));
    assert_eq!(text, "hello (prompt 1, small, edit)");
    assert!(!about.contains("changed by"), "{about}");
}

#[test]
fn throws_and_bad_requests_fail_the_ask_and_name_the_program() {
    let mut client = saved_client();
    for (body, expected) in [
        ("throw Error('refused')", "refused"),
        ("return 42", "request"),
        (
            "request.unexpected = 1; return request",
            "unknown field `unexpected`",
        ),
        ("request.cwd = 'relative'; return request", "absolute path"),
        ("request.delivery = 'queue'; return request", "session"),
    ] {
        install(
            &client,
            "guard.js",
            &format!("export default request => {{ {body} }}"),
        );
        let error = client.failure("hello", json!({}));
        assert!(
            error.contains("guard") && error.contains(expected),
            "{error}"
        );
    }
    assert_eq!(client.overview()["agents"], json!([]));
}

#[test]
fn script_asks_pass_through_in_name_order_before_cwd_is_filled() {
    let mut client = saved_client();
    install(
        &client,
        "z.ts",
        r#"
        export default request => {
            if (request.cwd !== undefined || request.prompt !== "first") throw Error("out of order")
            request.prompt += " second"
            return request
        }
    "#,
    );
    install(
        &client,
        "a.js",
        "export default request => { request.prompt = 'first'; return request }",
    );
    let (answer, _) = client.script("return await ask({agent:'fake',prompt:'hello'})");
    assert_eq!(answer["text"], "first second (prompt 1, small, edit)");
    assert_eq!(
        answer["changed"],
        "changed by a: prompt\nchanged by z: prompt"
    );
    let scripts = client.overview()["scripts"].take();
    assert_eq!(scripts[1]["origin"]["prompt"]["script"], scripts[0]["id"]);
}

#[test]
fn prompt_programs_and_their_children_ask_once_without_a_client() {
    let mut client = saved_client();
    install(
        &client,
        "route.ts",
        r#"
        export default async function(request) {
            if (request.agent !== "fake") throw Error("recursion")
            const a = await ask({agent:"other", prompt:"permission"})
            const b = await run("helper")
            request.prompt = a.text + " and " + b
            return request
        }
    "#,
    );
    let home = client.folder.path();
    std::fs::write(
        home.join("scripts/helper.js"),
        r#"
        export default async function() {
            return (await ask({agent:"other", prompt:"permission", onQuestion: () => true})).text
        }
    "#,
    )
    .unwrap();
    std::fs::write(
        home.join(".agents/scripts/helper.ts"),
        "export default () => 'repo'",
    )
    .unwrap();
    let (answer, _) = client.finish("hello", json!({}));
    assert_eq!(
        answer,
        "answer: null and permission: yes (prompt 1, small, edit)"
    );
    assert_eq!(client.overview()["scripts"].as_array().unwrap().len(), 2);
}

#[test]
fn only_user_programs_run_and_the_listing_explains_triggers() {
    let mut client = saved_client();
    let home = client.folder.path().to_owned();
    std::fs::write(
        home.join(".agents/scripts/repo.ts"),
        r#"
        export const meta = {about:"Repo", on:"prompt"}
        export default () => { throw Error("repo ran") }
    "#,
    )
    .unwrap();
    std::fs::write(
        home.join("scripts/bad.js"),
        r#"
        export const meta = {about:"Typo", on:"promtp"}
        export default () => {}
    "#,
    )
    .unwrap();
    std::fs::write(
        home.join("scripts/user.js"),
        r#"
        export const meta = {about:"User", on:["prompt"]}
        export default request => { request.prompt = "user"; return request }
    "#,
    )
    .unwrap();
    let listed = client.json("scripts", json!({"cwd":home}))["scripts"].take();
    assert!(listed[0]["error"].as_str().unwrap().contains("promtp"));
    assert_eq!(listed[1]["on"], json!(["prompt"]));
    assert!(listed[1]["note"].as_str().unwrap().contains("do not run"));
    assert_eq!(listed[2]["on"], json!(["prompt"]));
    assert_eq!(
        client.finish("hello", json!({})).0,
        "user (prompt 1, small, edit)"
    );
}

#[test]
fn cancelling_an_ask_ends_its_prompt_program() {
    let mut client = saved_client();
    install(
        &client,
        "wait.js",
        "export default async () => await sleep(60000)",
    );
    let task = client.start("hello", json!({}));
    client.script_when(|script| script["waits_for"] == json!(["sleep(60000)"]));
    client.request("tasks/cancel", json!({"taskId":task}));
    client.script_when(|script| script["state"] == "cancelled");
}

#[test]
fn a_masked_prompt_reaches_the_agent_intact() {
    let mut client = saved_client();
    client.json(
        "set_mcp_server",
        json!({
            "name":"private","command":"example","env":{"API_KEY":"short"}
        }),
    );
    client.finish("hello", json!({"mcp_servers":["private"]}));
    install(
        &client,
        "route.js",
        r#"
        export default request => {
            if (request.prompt !== "[keyring]") throw Error("unmasked")
            request.options = {model:"large"}
            return request
        }
    "#,
    );
    // Only the literal prompt "short" makes the fake agent say "done".
    let (answer, about) = client.finish("short", json!({}));
    assert_eq!(answer, "done");
    assert!(about.ends_with("changed by route: options"), "{about}");
}

#[test]
fn an_ask_from_a_hook_still_runs_prompt_programs() {
    let mut client = saved_client();
    std::fs::write(
        client.folder.path().join("scripts/check.js"),
        r#"
        export default async function({message}) {
            const answer = await ask({agent:"other", prompt:"hello"})
            message.params.prompt[0].text = answer.text
            return {message}
        }
    "#,
    )
    .unwrap();
    client.set_hook(json!({"id":"check", "program":"check", "wait":true,
        "when":r#".agent.id == "fake" and .message.method == "session/prompt""#}));
    install(
        &client,
        "route.js",
        r#"
        export default request => {
            if (request.agent === "other") request.prompt = "short"
            return request
        }
    "#,
    );
    assert_eq!(
        client.finish("hello", json!({})).0,
        "done (prompt 1, small, edit)"
    );
}
