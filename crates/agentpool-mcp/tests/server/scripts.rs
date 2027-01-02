//! Programs that run on the server.

use agentpool_core::shared_server::{Overview, ScriptState};

use super::*;

impl Client {
    /// Start a script and return its task.
    fn start_script(&mut self, code: &str) -> String {
        self.start_script_with(json!({ "code": code }))
    }

    fn start_script_with(&mut self, mut arguments: Value) -> String {
        if arguments.get("id").is_none() && arguments.get("cwd").is_none() {
            arguments["cwd"] = json!(self.folder.path());
        }
        let created = self.call("run_script", arguments);
        assert_eq!(created["resultType"], "task", "{created}");
        created["taskId"].as_str().unwrap().to_owned()
    }

    /// What a script returns, and what is said about it.
    fn script(&mut self, code: &str) -> (Value, String) {
        let task = self.start_script(code);
        let state = self.wait(&task);
        assert_eq!(state["result"]["isError"], false, "{state}");
        let (text, about) = texts(&state["result"]);
        (serde_json::from_str(&text).unwrap_or(json!(text)), about)
    }

    fn script_error(&mut self, code: &str) -> (String, String) {
        let task = self.start_script(code);
        let state = self.wait(&task);
        assert_eq!(state["result"]["isError"], true, "{state}");
        texts(&state["result"])
    }

    /// The only script, once it is as wanted.
    fn script_when(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        let overview = self.overview_when(|overview| wanted(&overview["scripts"][0]));
        overview["scripts"][0].clone()
    }

    fn leave(mut self) {
        drop(self.stdin.take());
        assert!(self.server.wait().unwrap().success());
    }

    fn answer(&mut self, task: &str, state: &Value, decision: &str) {
        let key = state["inputRequests"].as_object().unwrap().keys().next();
        let answer = json!({ "action": "accept", "content": { "decision": decision } });
        let answers = json!({ key.expect("a question"): answer });
        self.request(
            "tasks/update",
            json!({ "taskId": task, "inputResponses": answers }),
        );
    }
}

/// The JSON in the result of a task.
fn json_of(state: &Value) -> Value {
    let (text, _) = texts(&state["result"]);
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{state}"))
}

fn id_of(about: &str) -> String {
    let id = about.lines().next().unwrap().strip_prefix("script: ");
    id.expect(about).to_owned()
}

#[test]
fn a_program_asks_agents_and_goes_on() {
    let mut client = Client::with_tasks();
    let (answers, about) = client.script(
        r#"const schema: object = { type: "object", properties: { count: { type: "integer" } } };
        const [plain, data] = await Promise.all([
          ask({ agent: "fake", prompt: "hello" }),
          ask({ agent: "The fake", prompt: 'answer\n{"count": 3}', schema }),
        ]);
        console.log("both", { are: "there" }, [1]);
        const more = await ask({ agent: "fake", prompt: "again", session: plain.session });
        return { plain, value: data.value, text: data.text, same: more.session === plain.session, more: more.text }"#,
    );
    let session = answers["plain"]["session"].as_str().unwrap();
    assert_eq!(
        answers,
        json!({
            "plain": { "agent": "fake", "session": session, "text": "hello (prompt 1, small, edit)" },
            "value": { "count": 3 }, "text": r#"{"count":3}"#, "same": true,
            "more": "again (prompt 2, small, edit)",
        })
    );
    assert!(
        about.ends_with("\nlog:\nboth {\"are\":\"there\"} [1]"),
        "{about}"
    );
    assert!(id_of(&about).starts_with("script-"), "{about}");
}

#[test]
fn a_program_gets_what_was_used() {
    let mut client = Client::with_tasks();
    let (usage, _) = client.script(
        r#"const schema = { type: "object" };
        const one = await ask({ agent: "fake", prompt: "use" });
        const other = await ask({ agent: "fake", prompt: 'answer\n{}', schema });
        return [one.usage, "usage" in other]"#,
    );
    let used = json!({
        "context": 1500, "context_size": 10_000, "tokens": 2700, "session_cost": 0.3,
        "currency": "USD",
    });
    assert_eq!(usage, json!([used, false]));

    // Also of a prompt that is cancelled.
    let task = client.start_script(
        r#"const ended = await event("turn_ended", it => it.stopped_early === "cancelled");
        return ended.usage.tokens"#,
    );
    let ask = client.start("use and hang", json!({}));
    client.overview_when(|overview| overview["prompts"][0]["usage"]["tokens"] == 1200);
    client.request("tasks/cancel", json!({ "taskId": ask }));
    let state = client.wait(&task);
    assert_eq!(json_of(&state), 1200, "{state}");
}

#[test]
fn a_program_gets_the_files_of_pictures() {
    let mut client = Client::with_tasks();
    let (found, _) = client.script(
        r#"const { text, media } = await ask({ agent: "fake", prompt: "media a png" });
        const ended = await event("turn_ended");
        return { text, media, same: ended.media[0].file === media[0].file }"#,
    );
    let file = found["media"][0]["file"].as_str().unwrap();
    assert_eq!(std::fs::read(file).unwrap().len(), 8);
    let media = json!([{ "type": "image/png", "bytes": 8, "file": file }]);
    assert_eq!(found, json!({ "text": "a", "media": media, "same": true }));

    let (found, _) = client.script(
        r#"const { media, media_left_out } = await ask({ agent: "fake", prompt: "shots 12" });
        return [media.map(it => it.from ?? null).slice(0, 2), media_left_out]"#,
    );
    let expected = json!([[null, "Shot ../../3"], 2]);
    assert_eq!(found, expected);
}

#[test]
fn a_program_has_its_arguments_and_the_other_tools() {
    let mut client = Client::with_tasks();
    let task = client.start_script_with(json!({
        "args": { "names": ["fake"] },
        "code": r#"const info = await agents({ agent: args.names[0] });
            const { usage } = await sessions({ usage: "total", since: "1d" });
            const best = await agents({ pick: { best: "coding_agent" }, limit: 1 });
            const where = await ask({ agent: "fake", prompt: "where", cwd: "sub" });
            [info.agents[0].id, usage, best.models.length, where.text.startsWith(cwd), where.text.slice(-4), script]"#,
    }));
    // The last expression counts as well as a `return`.
    std::fs::create_dir(client.folder.path().join("sub")).unwrap();
    let state = client.wait(&task);
    let (text, about) = texts(&state["result"]);
    let expected = json!(["fake", [], 1, true, "/sub", id_of(&about)]);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        expected,
        "{state}"
    );
}

#[test]
fn a_program_can_compare_all_values_from_one_pick() {
    let mut client = Client::with_tasks();
    let (found, _) = client.script(
        r#"const { measures, min_only } = await agents({ measures: true });
        const pick = { best: "-price", min: { coding_agent: 50 }, max: { price: 9.25 },
            agents: ["fake", "other"], all_values: true };
        const { models } = await agents({ pick });
        const answer = await ask({ pick, prompt: "hello" });
        return [measures, min_only, models.length, models[0].values, answer.model, answer.values]"#,
    );
    let values =
        json!({ "coding_agent": 60, "price": 9.25, "speed": 75, "legal": 7.5, "webapps": 1200 });
    assert_eq!(
        found,
        json!([
            ["coding_agent", "legal", "price", "speed", "webapps"],
            ["quota"],
            1,
            values,
            "large",
            values
        ])
    );
}

#[test]
fn several_answers_come_as_a_list() {
    let mut client = Client::with_tasks();
    let pick = r#"pick: { best: "coding_agent", count: 2, agents: ["fake", "other"] }"#;
    let (found, _) = client.script(&format!(
        r#"return await ask({{ {pick}, prompt: "other fails" }})"#
    ));
    let answers = found["answers"].as_array().unwrap();
    assert_eq!(answers[0]["agent"], "fake");
    assert_eq!(
        (&answers[0]["text"], &answers[0]["model"]),
        (&json!("done"), &json!("large"))
    );
    assert_eq!(answers[1]["error"], "out of quota");
    assert_eq!(answers[0]["values"], json!({ "coding_agent": 60 }));
    assert_eq!(answers[1]["values"], json!({ "coding_agent": 50 }));
    assert!(
        found["about"]
            .as_str()
            .unwrap()
            .contains("Artificial Analysis")
    );
    let (error, _) = client.script_error(&format!(r#"await ask({{ {pick}, prompt: "fail" }})"#));
    assert!(
        error.contains("All have failed:\nfake: out of quota\nother: out of quota"),
        "{error}"
    );
}

#[test]
fn an_error_says_where_it_is() {
    let mut client = Client::with_tasks();
    let mut error = |code: &str| client.script_error(code).0;
    assert_eq!(
        error("const a = 1;\nfoo.bar()"),
        "ReferenceError: Unknown identifier 'foo'.\n    at <program>:2:1\n\n> 2 | foo.bar()"
    );
    let unknown = error("let x;\n\nawait ask({ agent: 'nobody', prompt: 'hi' })");
    assert!(
        unknown.starts_with("Error: There is no agent `nobody`. Known: off, fake"),
        "{unknown}"
    );
    // The call itself, not the statement it is in.
    assert!(
        unknown.ends_with("<program>:3:7\n\n> 3 | await ask({ agent: 'nobody', prompt: 'hi' })"),
        "{unknown}"
    );
    assert!(!unknown.contains("agentpool:"), "{unknown}");
    // The place of a call is known, too, if only others wait for its promise.
    let several = error(
        "const all = ['fail'].map(prompt =>\n  ask({ agent: 'fake', prompt }))\nawait Promise.all(all)",
    );
    assert!(
        several.starts_with("Error: out of quota\nsession: session-1"),
        "{several}"
    );
    assert!(
        several.ends_with("> 2 |   ask({ agent: 'fake', prompt }))"),
        "{several}"
    );
    let wrong = error("await ask({ agent: 'fake', promt: 'hi' })");
    assert!(
        wrong.contains("ask: unknown field `promt`, expected one of `agent`"),
        "{wrong}"
    );
    let function = error("await ask({ agent: 'fake', prompt: () => 1 })");
    assert!(
        function.contains("contains a function") && function.contains("> 1 |"),
        "{function}"
    );
    assert!(error("await sleep('soon')").contains("number of milliseconds"));

    // What can't be read as a program does not even start.
    let answer = client.call("run_script", json!({ "code": "const a = 1\nreturn a +" }));
    assert_eq!(answer["isError"], true, "{answer}");
    let (text, _) = texts(&answer);
    assert!(
        text.contains("SyntaxError") && text.contains("> 2 | return a +"),
        "{text}"
    );
    for (arguments, expected) in [
        (json!({}), "Give either the `code`"),
        (json!({ "code": "1", "cwd": "here" }), "absolute path"),
        (json!({ "id": "script-1", "args": 1 }), "leave them out"),
        (json!({ "id": "script-1" }), "There is no script `script-1`"),
    ] {
        let answer = client.call("run_script", arguments);
        assert!(texts(&answer).0.contains(expected), "{answer}");
    }
    let states = client.overview()["scripts"].take();
    let states = states.as_array().unwrap();
    assert!(
        states.iter().all(|script| script["state"] == "failed"),
        "{states:?}"
    );
}

#[test]
fn a_promise_nobody_awaits_does_not_fail_in_silence() {
    let mut client = Client::with_tasks();
    let (result, about) =
        client.script("ask({ agent: 'nobody', prompt: 'hi' })\nawait sleep(200)\nreturn 'done'");
    assert_eq!(result, "done");
    assert!(
        about.contains("un-awaited promise: Error: There is no agent `nobody`"),
        "{about}"
    );
    assert!(about.contains("> 1 | ask({ agent: 'nobody'"), "{about}");
    // Also seen while the program goes on.
    let task = client.start_script("ask({ agent: 'nobody', prompt: 'hi' }); await sleep(1e12)");
    let start = Instant::now();
    loop {
        let state = client.request("tasks/get", json!({ "taskId": task }));
        let message = state["statusMessage"].as_str().unwrap_or_default();
        if message.starts_with("Error: There is no agent") {
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{state}");
    }
}

#[test]
fn prompts_that_still_run_at_the_end_are_cancelled() {
    let mut client = Client::with_tasks();
    let (first, about) = client.script(
        "return (await Promise.race([ask({ agent: 'fake', prompt: 'hang' }), ask({ agent: 'other', prompt: 'hello' })])).agent",
    );
    assert_eq!(first, "other");
    assert!(
        about.contains("Still running at the end, so cancelled: fake, \"hang\""),
        "{about}"
    );
    client.overview_when(|overview| overview["prompts"] == json!([]));
    let (error, about) = client.script_error(
        "await Promise.all([ask({ agent: 'fake', prompt: 'hang' }), ask({ agent: 'fake', prompt: 'fail' })])",
    );
    assert!(error.starts_with("Error: out of quota"), "{error}");
    assert!(about.contains("cancelled: fake, \"hang\""), "{about}");
    client.overview_when(|overview| overview["prompts"] == json!([]));
}

#[test]
fn cancelling_a_script_cancels_its_prompts_and_removes_their_worktrees() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    let code = format!(
        "console.log('starts'); await ask({{ agent: 'fake', prompt: 'hang', cwd: {repo:?}, worktree: true }})"
    );
    let task = client.start_script(&code);
    let overview = client.overview_when(|overview| overview["prompts"][0]["session"].is_string());
    let script = &overview["scripts"][0];
    assert_eq!(overview["prompts"][0]["script"], script["id"]);
    assert_eq!(
        (&script["state"], &script["client"]),
        (&json!("running"), &json!("test"))
    );
    assert_eq!(script["waits_for"], json!(["answer of fake, \"hang\""]));
    assert_eq!(script["last_log"], "starts");
    assert_eq!(worktrees(&repo).len(), 1);
    client.request("tasks/cancel", json!({ "taskId": task }));
    assert_eq!(client.wait(&task)["status"], "cancelled");
    let script = client.script_when(|script| script["state"] == "cancelled");
    client.overview_when(|overview| overview["prompts"] == json!([]));
    wait_until("the worktree goes", || worktrees(&repo).is_empty());

    // Its log is still there, and it can't be cancelled again.
    let task = client.start_script_with(json!({ "id": script["id"] }));
    let state = client.wait(&task);
    let (text, about) = texts(&state["result"]);
    assert_eq!(text, "The script was cancelled.");
    // After it there may be a line about the prompt, if the script went before its prompt did.
    assert!(about.contains("log:\nstarts"), "{about}");
    let again = client.call("cancel_prompt", json!({ "script": script["id"] }));
    assert!(texts(&again).0.contains("has ended already"), "{again}");
}

#[test]
fn a_program_that_never_ends_blocks_nothing_and_can_be_stopped() {
    let mut client = Client::with_tasks();
    let loops = [
        "while (true) {}",
        "for (;;) await null",
        "const again = async () => { for (;;) await 1 }; again(); await again()",
        // One step of the engine that takes for ever.
        "'a'.repeat(40).match(/^(a+)+b$/)",
        "for (;;) { try { while (true) {} } catch {} }",
    ];
    // More than the server has threads.
    let count = std::thread::available_parallelism()
        .map_or(8, usize::from)
        .min(8);
    let codes = loops.iter().cycle().take(count + loops.len());
    let tasks: Vec<_> = codes.map(|code| client.start_script(code)).collect();
    let (answer, _) = client.finish("hello", json!({}));
    assert_eq!(answer, "hello (prompt 1, small, edit)");
    for task in &tasks[1..] {
        client.request("tasks/cancel", json!({ "taskId": task }));
        assert_eq!(client.wait(task)["status"], "cancelled");
    }
    client.overview_when(|overview| {
        let scripts = overview["scripts"].as_array().unwrap();
        scripts.iter().filter(|s| s["state"] == "running").count() == 1
    });
    // The other one ends with the server.
    let start = Instant::now();
    client.leave();
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_script_that_takes_too_much_memory_ends_alone() {
    let mut client = Client::with_tasks();
    let (error, _) =
        client.script_error("const all = []; for (;;) all.push('x'.repeat(1e6) + all.length)");
    assert_eq!(error, "The program has used over 256 MB of memory.");
    assert_eq!(client.script("return 1 + 1").0, 2);
}

#[test]
fn a_large_result_is_cut_and_can_be_read_in_parts() {
    let mut client = Client::with_tasks();
    let task = client.start_script(
        "for (let i = 0; i < 5000; i++) console.log('line', i); return { a: 'ä'.repeat(50000), b: 2 }",
    );
    let state = client.wait(&task);
    let (text, about) = texts(&state["result"]);
    assert!(
        text.len() < 41_000 && text.contains("[cut off here: 100"),
        "{}",
        text.len()
    );
    assert!(about.len() < 20_000 && about.contains("earlier lines are left out]\nline "));
    assert!(about.ends_with("line 4999"), "{about}");
    let id = id_of(&about);
    assert!(
        about.contains(&format!("await result(\"{id}\")")),
        "{about}"
    );
    let code = format!("const all = await result(\"{id}\"); return [all.a.length, all.b]");
    assert_eq!(client.script(&code).0, json!([50000, 2]));
    let (error, _) = client.script_error("return ['x'.repeat(9e6), 'x'.repeat(9e6)]");
    assert_eq!(error, "The result is over 16 MB: return less.");
}

#[test]
fn a_script_goes_on_without_its_client() {
    let shared = Shared::start(&folder());
    let mut one = shared.client("one");
    one.start_script(
        "const before = await ask({ agent: 'fake', prompt: 'hello' }); const { text } = await ask({ agent: 'fake', prompt: 'permission' }); return [before.text, text]",
    );
    one.overview_when(|overview| overview["prompts"][0]["waits_for_answer"] == true);
    one.leave();

    // Nobody answers for the user: the question waits.
    let mut two = shared.client("two");
    let script = two.script_when(|script| script["open_questions"].is_array());
    assert_eq!(
        (&script["client"], &script["state"]),
        (&json!("one"), &json!("running"))
    );
    let trace = two.json("script_trace", json!({"id":script["id"]}));
    assert_eq!(trace["state"], "running");
    assert_eq!(trace["origin"]["client"], "one");
    assert_eq!(trace["entries"][1]["result"]["session"], "session-1");
    assert_eq!(trace["entries"][2]["input"]["prompt"], "permission");
    let question = script["open_questions"][0].as_str().unwrap();
    assert!(question.contains("rm -rf build"), "{question}");

    // One who only waits for it can stop doing so.
    let wait = json!({ "id": script["id"] });
    let task = two.start_script_with(wait.clone());
    assert_eq!(two.wait(&task)["status"], "input_required");
    two.request("tasks/cancel", json!({ "taskId": task }));
    assert_eq!(two.wait(&task)["status"], "cancelled");

    // Several are asked, and the first answer counts.
    let mut three = shared.client("three");
    let (task_two, task_three) = (
        two.start_script_with(wait.clone()),
        three.start_script_with(wait.clone()),
    );
    assert_eq!(three.wait(&task_three)["status"], "input_required");
    let state = two.wait(&task_two);
    assert_eq!(state["status"], "input_required");
    two.answer(&task_two, &state, "yes");
    let expected = r#"["hello (prompt 1, small, edit)","permission: yes"]"#;
    for (client, task) in [(&mut two, task_two), (&mut three, task_three)] {
        let start = Instant::now();
        let state = loop {
            let state = client.wait(&task);
            if state["status"] == "completed" {
                break state;
            }
            assert!(start.elapsed() < PATIENCE, "{state}");
        };
        assert_eq!(texts(&state["result"]).0, expected);
    }
    // Later the result is there at once.
    let mut four = shared.client("four");
    assert_eq!(four.overview()["scripts"][0]["state"], "finished");
    let task = four.start_script_with(wait);
    assert_eq!(texts(&four.wait(&task)["result"]).0, expected);
}

#[test]
fn the_app_sees_scripts_and_can_cancel_them() {
    let shared = Shared::start(&folder());
    let app: SharedServer = serde_json::from_value(file_of_server(&shared.folder).1).unwrap();
    let mut one = shared.client("one");
    one.script_error("throw new Error('no')");
    let code = "console.log('asks'); return await ask({ agent: 'fake', prompt: 'permission' })";
    one.start_script(code);
    one.overview_when(|overview| overview["scripts"][1]["open_questions"].is_array());

    let Overview {
        prompts, scripts, ..
    } = app.overview().unwrap();
    let [failed, asks] = &scripts[..] else {
        panic!("{scripts:?}");
    };
    assert_eq!(failed.state, ScriptState::Failed);
    assert!(failed.error.as_ref().unwrap().contains("no"), "{failed:?}");
    assert!(failed.ended >= Some(failed.since));
    assert_eq!((asks.state, &*asks.code), (ScriptState::Running, code));
    assert_eq!(asks.client.as_deref(), Some("one"));
    assert_eq!(asks.last_log.as_deref(), Some("asks"));
    assert_eq!((asks.waits_for.len(), asks.open_questions.len()), (1, 1));
    assert_eq!(prompts[0].script.as_ref(), Some(&asks.id));

    assert!(app.cancel_script(&failed.id).is_err());
    app.cancel_script(&asks.id).unwrap();
    one.overview_when(|overview| overview["scripts"][1]["state"] == "cancelled");
    assert_eq!(app.overview().unwrap().prompts, []);
}

#[test]
fn a_client_without_tasks_waits_for_the_script() {
    let shared = Shared::start(&folder());
    let mut one = shared.client("one");
    one.capabilities = json!({});
    let result = one.call(
        "run_script",
        json!({ "code": "return (await ask({ agent: 'fake', prompt: 'hello' })).text" }),
    );
    assert_eq!(
        texts(&result).0,
        "hello (prompt 1, small, edit)",
        "{result}"
    );

    let send = |client: &mut Client, message: Value| {
        writeln!(client.stdin.as_mut().unwrap(), "{message}").unwrap();
    };
    let call = |client: &mut Client| {
        let request = json!({
            "jsonrpc": "2.0", "id": 77, "method": "tools/call",
            "params": { "name": "run_script", "arguments": { "code": "await sleep(1e9)" }, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": { "name": client.name, "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": {},
            } },
        });
        writeln!(client.stdin.as_mut().unwrap(), "{request}").unwrap();
    };
    let running = |overview: &Value| {
        let scripts = overview["scripts"].as_array().unwrap();
        scripts.iter().filter(|s| s["state"] == "running").count()
    };
    // Cancelled, the script ends.
    call(&mut one);
    one.overview_when(|overview| running(overview) == 1);
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 77 } });
    send(&mut one, cancel);
    one.overview_when(|overview| running(overview) == 0);
    // If the client is gone, it goes on.
    call(&mut one);
    one.overview_when(|overview| running(overview) == 1);
    one.leave();
    let mut two = shared.client("two");
    std::thread::sleep(Duration::from_millis(300));
    let overview = two.overview();
    assert_eq!(running(&overview), 1, "{overview}");
    let script = overview["scripts"][2]["id"].clone();
    assert_eq!(
        overview["scripts"][2]["waits_for"],
        json!(["sleep(1000000000)"])
    );
    let cancelled = two.call("cancel_prompt", json!({ "script": script }));
    assert_eq!(
        texts(&cancelled).0,
        format!("Cancelled `{}`.", script.as_str().unwrap())
    );
    two.overview_when(|overview| running(overview) == 0);
}

#[test]
fn many_scripts_run_at_once() {
    let mut client = Client::with_tasks();
    let tasks: Vec<_> = (0..30)
        .map(|n| {
            client.start_script(&format!(
                "let sum = 0; for (let i = 0; i < 1e5; i++) sum += i % 2; await sleep(50); return (await ask({{ agent: 'fake', prompt: 'n{n}' }})).text.split(' ')[0] + sum"
            ))
        })
        .collect();
    for (n, task) in tasks.iter().enumerate() {
        let state = client.wait(task);
        assert_eq!(texts(&state["result"]).0, format!("n{n}50000"), "{state}");
    }
}

/// Wait until the only running script waits for an event.
fn listening(client: &mut Client) {
    client.script_when(|script| script["waits_for"].to_string().contains("event"));
}

#[test]
fn a_script_waits_for_the_prompts_of_others() {
    let shared = Shared::start(&folder());
    let mut one = shared.client("one");
    one.start_script(
        r#"const seen = [];
        while (seen.length < 3) seen.push(await event("turn_ended", it => it.script !== script));
        return [seen, (await ask({ agent: "fake", prompt: `after ${seen[0].text}` })).text]"#,
    );
    listening(&mut one);
    one.leave();

    let mut two = shared.client("two");
    let asked = two.start("hello", json!({}));
    two.wait(&asked);
    two.failure("fail", json!({}));
    let hangs = two.start("hang", json!({}));
    two.overview_when(|overview| overview["prompts"][0]["session"].is_string());
    two.request("tasks/cancel", json!({ "taskId": hangs }));

    let id = two.overview()["scripts"][0]["id"].clone();
    let task_two = two.start_script_with(json!({ "id": id }));
    let state = two.wait(&task_two);
    let found = json_of(&state);
    let folder = two.folder.path();
    let hello = json!({
        "name": "turn_ended", "agent": "fake", "session": found[0][0]["session"], "cwd": folder,
        "client": "two", "text": "hello (prompt 1, small, edit)",
    });
    assert_eq!(found[0][0], hello);
    assert_eq!(found[0][1]["error"], "out of quota", "{found}");
    assert_eq!(found[0][2]["stopped_early"], "cancelled", "{found}");
    let after = "after hello (prompt 1, small, edit) (prompt 1, small, edit)";
    assert_eq!(found[1], after);
}

#[test]
fn events_between_two_calls_are_not_missed() {
    let mut client = Client::with_tasks();
    let (found, _) = client.script(
        r#"const agent = "fake";
        await ask({ agent, prompt: "call" });
        await ask({ agent, prompt: "second" });
        const call = await event("tool_call_ended");
        // What does not fit stays for later, also what is older.
        const second = await event("turn_ended", async it => it.text.startsWith("second"));
        const first = await event(["question", "turn_ended"]);
        const start = Date.now();
        const none = await event("turn_ended", { timeout: 50 });
        const nothing = await event(["tool_call_ended", "turn_ended"], () => true, { timeout: 0 });
        const started = await event();
        const waited = Date.now() - start;
        return { call, second: second.text, first: first.text, none, nothing, started, waited: waited > 45 && waited < 5000, own: call.script === script }"#,
    );
    let call = &found["call"];
    assert_eq!(
        found,
        json!({
            "call": {
                "name": "tool_call_ended", "agent": "fake", "session": call["session"], "cwd": client.folder.path(),
                "client": "test", "script": call["script"],
                "call": "call", "title": "Read a.txt", "kind": "read", "status": "completed",
                "input": { "path": "a.txt" }, "text": "what is in it", "files": ["/a.txt"],
            },
            "second": "second (prompt 1, small, edit)", "first": "done",
            "none": null, "nothing": null,
            "started": { "name": "agent_started", "agent": "fake" },
            "waited": true, "own": true,
        })
    );
}

#[test]
fn a_script_hears_of_agents_and_questions() {
    let mut client = Client::with_tasks();
    let task = client.start_script(
        r#"const seen = [];
        for (;;) {
          const it = await event(["agent_started", "agent_ended", "question"]);
          seen.push(it);
          if (seen.length === 4) return seen;
        }"#,
    );
    listening(&mut client);
    let asked = client.start("permission", json!({}));
    let state = client.wait(&asked);
    client.answer(&asked, &state, "yes");
    client.wait(&asked);
    client.failure("crash", json!({}));
    client.start("hello", json!({}));
    let state = client.wait(&task);
    let seen = json_of(&state);
    let seen = seen.as_array().unwrap();
    let names: Vec<_> = seen.iter().map(|it| it["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["agent_started", "question", "agent_ended", "agent_started"]
    );
    let question = &seen[1];
    assert_eq!(
        (
            &question["kind"],
            &question["client"],
            &question["options"][2]
        ),
        (
            &json!("permission"),
            &json!("test"),
            &json!({ "id": "yes", "name": "Yes", "allows": true })
        )
    );
    assert!(seen[2]["reason"].is_string(), "{}", seen[2]);
}

#[test]
fn scripts_tell_each_other_what_they_like() {
    let shared = Shared::start(&folder());
    let (mut one, mut two) = (shared.client("one"), shared.client("two"));
    let task = one.start_script("return await event('review_done')");
    listening(&mut one);
    let (sent, _) = two.script(
        "emit('review_done', { files: ['a'] }); return [script, await event('review_done')]",
    );
    let state = one.wait(&task);
    let got = json_of(&state);
    assert_eq!(
        got,
        json!({ "name": "review_done", "script": sent[0], "data": { "files": ["a"] } })
    );
    assert_eq!(sent[1], got);
    for (code, wanted) in [
        (
            "\nemit('turn_ended', {})",
            "Only the server sends `turn_ended`: take another name.",
        ),
        (
            "\nemit()",
            "`emit` takes the name of an event and its data.",
        ),
        (
            "\nemit('a', Array(100).fill('x'.repeat(100000)))",
            "The data of `a` is too large: 10000301 bytes, 8 MB are the most.",
        ),
        (
            "\nawait event('a', 5)",
            "The filter of `event` has to be a function.",
        ),
        (
            "\nawait event({})",
            "`event` takes the name of an event or a list of them",
        ),
        (
            "\nawait event('a', { timeout: '5' })",
            "The `timeout` of `event` has to be a number of milliseconds.",
        ),
        (
            "\nawait ask({ agent: 'fake', prompt: 'a', onQuestion: true })",
            "`onQuestion` has to be a function.",
        ),
        (
            "emit('a')\nawait event('a', it => it.no.where)",
            "Cannot read properties of undefined",
        ),
    ] {
        let (error, _) = two.script_error(code);
        assert!(error.contains(wanted), "{error}");
        assert!(
            error.contains("> 2 | ") && !error.contains("agentpool:"),
            "{error}"
        );
    }
}

#[test]
fn a_program_answers_the_questions_of_its_agents() {
    let mut client = Client::with_tasks();
    let (found, _) = client.script(
        r#"const answers = ["always", true, false];
        const seen = [];
        const texts = [];
        for (const answer of answers) {
          const { text } = await ask({ agent: "fake", prompt: "permission", onQuestion: async it => { await sleep(1); seen.push(it); return answer } });
          texts.push(text);
        }
        const form = await ask({ agent: "fake", prompt: "form", onQuestion: it => { seen.push(it); return { name: "a" } } });
        const none = await ask({ agent: "fake", prompt: "hello", onQuestion: () => { throw "never" } });
        return { texts, form: form.text, none: none.text, permission: seen[0], question: seen[3] }"#,
    );
    assert_eq!(
        found["texts"],
        json!(["permission: always", "permission: yes", "permission: no"])
    );
    assert_eq!(
        (&found["form"], &found["none"]),
        (
            &json!("answer: \"a\""),
            &json!("hello (prompt 1, small, edit)")
        )
    );
    let permission = &found["permission"];
    assert_eq!(permission["agent"], "fake");
    assert!(
        permission["message"]
            .as_str()
            .unwrap()
            .contains("rm -rf build")
    );
    assert_eq!(permission["options"][0]["id"], "all");
    assert_eq!(permission["command"], "rm -rf build");
    assert_eq!(permission["tool"]["kind"], "execute");
    let question = &found["question"];
    assert_eq!(
        (
            &question["kind"],
            &question["message"],
            &question["schema"]["properties"]
        ),
        (
            &json!("form"),
            &json!("Which one?"),
            &json!({ "name": { "type": "string" } })
        )
    );
}

#[test]
fn an_answer_that_is_none_goes_wrong_where_it_is_given() {
    let mut client = Client::with_tasks();
    let ask = |prompt: &str, handler: &str| {
        format!("return await ask({{ agent: 'fake', prompt: '{prompt}', onQuestion: {handler} }})")
    };
    for (prompt, handler, wanted) in [
        (
            "permission",
            "() => 'maybe'",
            "\"maybe\" is no answer to this permission. It can be the ID of an option (all, always, yes, no), true to allow it once or false.",
        ),
        (
            "form",
            "() => ({ name: 5 })",
            "The answer does not fit the form: 5 is not of type \"string\"",
        ),
        ("form", "() => 'a'", "\"a\" is no answer to this question."),
        (
            "permission",
            "it => it.no.where",
            "Cannot read properties of undefined",
        ),
    ] {
        let (error, _) = client.script_error(&ask(prompt, handler));
        assert!(error.contains(wanted), "{error}");
        // The prompt does not go on without it.
        client.overview_when(|overview| overview["prompts"] == json!([]));
    }
    // Without an answer the user is asked.
    let task = client.start_script(&ask("permission", "it => undefined"));
    let state = client.wait(&task);
    assert_eq!(state["status"], "input_required", "{state}");
    client.answer(&task, &state, "yes");
    let start = Instant::now();
    let state = loop {
        let state = client.wait(&task);
        if state["status"] == "completed" {
            break state;
        }
        assert!(start.elapsed() < PATIENCE, "{state}");
    };
    assert!(
        texts(&state["result"]).0.contains("permission: yes"),
        "{state}"
    );
}

/// Those of the docs and of the tool's description do what they say.
#[test]
fn the_examples_work() {
    let folder = folder();
    let profile = |id: &str, kind: &str| {
        let source = json!({ "type": "custom", "command": example("fake_agent"), "args": [kind] });
        json!({ "id": id, "name": id, "source": source })
    };
    let agents = [
        ("codex", "says-yes"),
        ("claude", "says-no"),
        ("gemini", "says-yes"),
    ];
    let agents = agents.map(|(id, kind)| profile(id, kind));
    let profiles = folder.path().join("agents.json");
    std::fs::write(profiles, json!({ "agents": agents }).to_string()).unwrap();
    let repo = repository(&folder);
    let shared = Shared::start(&folder);
    let (mut client, mut other) = (shared.client("test"), shared.client("other"));

    let docs = include_str!("../../../../docs/site/scripts.md");
    let blocks = docs.split("```js\n").skip(1);
    let mut examples: Vec<_> = blocks
        .map(|block| block.split("```").next().unwrap().to_owned())
        .collect();
    assert_eq!(examples.len(), 9);
    let says = examples.remove(3);
    assert!(says.contains(" say("), "{says}");
    let run_folder = examples.remove(1).replace("/abs/path", ".");
    let tools = client.request("tools/list", json!({}));
    let tools = tools["tools"].as_array().unwrap();
    let tool = tools.iter().find(|tool| tool["name"] == "run_script");
    let description = tool.unwrap()["description"].as_str().unwrap();
    let blocks = description.split("\n\n");
    let blocks: Vec<_> = blocks
        .filter_map(|block| block.split_once(":\nconst "))
        .map(|(_, code)| format!("const {code}"))
        .collect();
    assert_eq!(blocks.len(), 2, "{description}");
    examples.extend(blocks);
    examples.push(run_folder);
    examples.push(says);

    let mut run = |code: &str| {
        let files = ["a", "b", "c", "d", "e"];
        let args = json!({ "task": "edit", "files": files, "folders": [repo] });
        client.start_script_with(json!({ "code": code, "cwd": repo, "args": args }))
    };
    // Two wait for a prompt of somebody else, so nothing else may run yet.
    let mut tasks = std::collections::BTreeMap::new();
    for index in [3, 8] {
        tasks.insert(index, run(&examples[index]));
    }
    other.overview_when(|overview| {
        let scripts = overview["scripts"].as_array().unwrap();
        let waits = |script: &&Value| script["waits_for"] == json!(["event turn_ended"]);
        scripts.iter().filter(waits).count() == 2
    });
    let task = other.start("hello", json!({ "agent": "codex", "cwd": repo }));
    other.wait(&task);
    for (index, code) in examples.iter().enumerate() {
        tasks.entry(index).or_insert_with(|| run(code));
    }
    let results = tasks.values().map(|task| {
        let state = client.wait(task);
        assert_eq!(state["result"]["isError"], false, "{state}");
        texts(&state["result"])
    });
    let (results, about): (Vec<_>, Vec<_>) = results.unzip();
    let settled = r#"Settle this: [{"ok":true,"#;
    assert!(results[0].starts_with(settled), "{results:?}");
    let fix = "Fix the failing tests.";
    assert!(results[1].starts_with(fix), "{results:?}");
    let fixed: Value = serde_json::from_str(&results[2]).unwrap();
    assert_eq!(fixed["unfinished"], true, "{results:?}");
    let review = "Review the uncommitted changes. They were made for: hello (prompt 1";
    assert!(results[3].starts_with(review), "{results:?}");
    let files: Value = serde_json::from_str(&results[4]).unwrap();
    assert_eq!(files.as_object().unwrap().len(), 5, "{results:?}");
    assert_eq!(results[5], "green");
    let ci = "The CI says: green.";
    assert!(results[6].starts_with(ci), "{results:?}");
    assert!(results[7].starts_with(settled), "{results:?}");
    assert!(results[8].starts_with(review), "{results:?}");
    assert!(
        about[10].contains("(1 of 1) has gaps: because"),
        "{about:?}"
    );
}

#[test]
fn a_program_is_told_and_can_be_stricter() {
    let mut client = Client::with_tasks();
    permissions::allow(&client.folder, &["fake"]);
    let task = client.start_script(
        r#"const one = { agent: "fake", prompt: "permission", onQuestion: () => false };
        const allowed = await ask(one);
        const refused = await ask({ ...one, permissions: "ask" });
        const error = await ask({ ...one, permissions: "allow" }).catch(it => it.message);
        const ended = await event("turn_ended");
        return { allowed, refused, error, ended }"#,
    );
    let state = client.wait(&task);
    let found = json_of(&state);
    let expected = json!({
        "agent": "fake", "session": "session-1", "text": "permission: yes", "permissions_allowed": 1,
    });
    assert_eq!(found["allowed"], expected);
    assert_eq!(found["ended"]["permissions_allowed"], 1);
    assert_eq!(found["refused"]["text"], "permission: no");
    assert_eq!(found["refused"].get("permissions_allowed"), None);
    let error = found["error"].as_str().unwrap();
    assert!(error.contains("the user sets"), "{error}");
}

#[test]
fn acp_access_parallel_forks_have_their_own_history() {
    let mut client = Client::with_tasks();
    let (branches, _) = client.script(
        r#"
        const {session} = await ask({agent:"fake", prompt:"read"})
        return await Promise.all(["a","b"].map(prompt => ask({agent:"fake", fork:session, prompt})))
    "#,
    );
    assert_ne!(branches[0]["session"], branches[1]["session"]);
    for (i, prompt) in ["a", "b"].iter().enumerate() {
        assert_eq!(
            branches[i]["text"],
            format!("{prompt} (prompt 2, small, edit)")
        );
        let next = client.finish("next", json!({"session": branches[i]["session"]}));
        assert_eq!(next.0, "next (prompt 3, small, edit)");
    }
    let source = client.finish("source", json!({"session":"session-1"}));
    assert_eq!(source.0, "source (prompt 2, small, edit)");
}

#[test]
fn every_server_tool_is_a_script_function() {
    let mut client = Client::with_tasks();
    let listed = client.request("tools/list", json!({}));
    let names: Value = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].clone())
        .collect();
    let (result, _) = client.script(
        r#"
        const names = Object.keys(tools).filter(name => typeof tools[name] === 'function')
        const text = await tools.ask_agent({agent:"fake", prompt:"hello"})
        const log = await tools.acp_log({agent:"fake", method:"session/new", from:"client"})
        const session = log.messages.length
        const data = await tools.run_script({code:'return JSON.stringify({test: 42})'})
        const servers = await tools.mcp_servers()
        return {names, text, session, data, servers, alias: decide === tools.decide}
    "#,
    );
    assert_eq!(result["names"], names);
    assert_eq!(result["text"], "hello (prompt 1, small, edit)");
    assert_eq!(result["session"], 1);
    assert_eq!(result["data"]["test"], 42);
    assert_eq!(result["servers"]["servers"], json!([]));
    assert_eq!(result["alias"], true);
}

fn saved_client() -> Client {
    let folder = folder();
    let mut command = server(&folder);
    command
        .arg("--alone")
        .env("AGENTPOOL_MCP_TEST_MEMORY_STORE", "1");
    for dir in ["scripts", ".agents/scripts"] {
        std::fs::create_dir_all(folder.path().join(dir)).unwrap();
    }
    Client::of(command, &folder, can_all())
}

#[test]
fn saved_programs_are_listed_without_running_and_checked_before_start() {
    let mut client = saved_client();
    let cwd = client.folder.path().to_owned();
    let repo = cwd.join(".agents/scripts");
    let user = cwd.join("scripts");
    std::fs::write(
        user.join("build.ts"),
        "export default function() { return 'user' }",
    )
    .unwrap();
    std::fs::write(user.join("other.js"), "export default () => 'ok'").unwrap();
    std::fs::write(repo.join("broken.ts"), "export default function( {").unwrap();
    let path = repo.join("build.js");
    std::fs::write(
        &path,
        r#"
        export const meta = {about:'Run a build'}
        export const options = {
          mode: {type:'string', enum:['test','release'], default:'test'},
          count: {type:'integer', minimum:1, default:2},
        }
        function readMode() { return set.mode }
        export default function({mode, count}, dice, options) {
          if (dice !== undefined) throw new Error('unexpected dice')
          return [mode, count, readMode(), options.mode, 'export default function']
        }
    "#,
    )
    .unwrap();
    std::fs::write(
        repo.join("never.ts"),
        "throw new Error('ran while listing'); export default function () {}",
    )
    .unwrap();
    let (listed, _) = client.script("return (await tools.scripts()).scripts");
    assert_eq!(listed.as_array().unwrap().len(), 4, "{listed}");
    assert!(listed[0]["error"].as_str().unwrap().contains("Syntax"));
    assert_eq!(listed[1]["path"], json!(path));
    assert_eq!(listed[1]["folder"], "repo");
    assert_eq!(listed[1]["about"], "Run a build");
    assert_eq!(listed[1]["options"]["mode"]["default"], "test");
    assert_eq!(listed[1]["options"]["count"]["type"], "integer");
    assert!(listed[2].get("error").is_none());
    assert_eq!(listed[3]["folder"], "user");

    for (mut request, expected) in [
        (
            json!({"name":"build","code":"return 1"}),
            vec!["code", "name"],
        ),
        (json!({"name":"../build"}), vec!["../build", "scripts"]),
        (
            json!({"name":"build","args":{"mod":true}}),
            vec!["mod", "mode", "count"],
        ),
        (
            json!({"name":"build","args":{"mode":"debug"}}),
            vec!["mode", "test", "release"],
        ),
        (
            json!({"name":"build","args":{"count":false}}),
            vec!["count", "integer"],
        ),
    ] {
        request["cwd"] = json!(cwd);
        let reply = client.call("run_script", request);
        assert_eq!(reply["isError"], true, "{reply}");
        for word in expected {
            assert!(texts(&reply).0.contains(word), "{reply}");
        }
    }
    assert_eq!(client.overview()["scripts"].as_array().unwrap().len(), 1);
    let task = client.start_script_with(json!({"name":"build","args":{"mode":"release"}}));
    assert_eq!(
        json_of(&client.wait(&task)),
        json!([
            "release",
            2,
            "release",
            "release",
            "export default function"
        ])
    );
    let task = client.start_script_with(json!({"name":"build","cwd":user}));
    assert_eq!(texts(&client.wait(&task)["result"]).0, "user");
}

#[test]
fn saved_child_returns_its_value_and_forwards_questions() {
    let mut client = saved_client();
    std::fs::write(
        client.folder.path().join("scripts/query.ts"),
        r#"
        export const options = {agent: {type:'string', default:'fake'}} as const
        export default async function query({agent}: {agent:string}) {
          const answer = await ask({agent, prompt:'permission'})
          return answer.text
        }
    "#,
    )
    .unwrap();
    let task = client.start_script("return await run('query')");
    let state = client.wait(&task);
    assert_eq!(state["status"], "input_required", "{state}");
    let listing = client.overview()["scripts"].take();
    assert_eq!(listing[1]["name"], "query");
    assert_eq!(listing[1]["parent"], listing[0]["id"]);
    assert_eq!(listing[1]["state"], "running");
    client.answer(&task, &state, "yes");
    let start = Instant::now();
    loop {
        let state = client.wait(&task);
        if state["status"] == "completed" {
            assert!(
                texts(&state["result"]).0.contains("permission: yes"),
                "{state}"
            );
            break;
        }
        assert!(start.elapsed() < PATIENCE, "{state}");
    }
}

#[test]
fn saved_readme_example_builds_and_reviews() {
    let mut client = saved_client();
    let example = include_str!("../../README.md")
        .split_once("### Saved programs")
        .unwrap()
        .1
        .split_once("```ts\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    std::fs::write(
        client.folder.path().join(".agents/scripts/build-review.ts"),
        example,
    )
    .unwrap();
    let missing = client.call(
        "run_script",
        json!({"name":"build-review","cwd":client.folder.path()}),
    );
    assert!(
        texts(&missing).0.contains("Missing input `task`"),
        "{missing}"
    );
    let (answer, _) =
        client.script("return await run('build-review', {task:'hello', pair:['fake','other']})");
    assert_eq!(answer["build"]["agent"], "fake", "{answer}");
    assert_eq!(answer["review"]["agent"], "other", "{answer}");
}

#[test]
fn saved_child_stops_with_its_parent() {
    let mut client = saved_client();
    std::fs::write(
        client.folder.path().join("scripts/wait.js"),
        "export default async function() { return await event('stop') }",
    )
    .unwrap();
    let task = client.start_script("return await run('wait')");
    let running = client.overview_when(|list| list["scripts"][1]["state"] == "running");
    let id = &running["scripts"][0]["id"];
    let (answer, _) = client.script(&format!(
        "return await tools.cancel_prompt({{script:{id}}})"
    ));
    assert!(
        answer.as_str().unwrap().starts_with("Cancelled"),
        "{answer}"
    );
    client.overview_when(|list| list["scripts"][1]["state"] == "cancelled");
    assert!(texts(&client.wait(&task)["result"]).0.contains("cancelled"));
}

#[test]
fn saved_input_and_options_share_one_argument_object() {
    let mut client = saved_client();
    std::fs::write(
        client.folder.path().join("scripts/job.ts"),
        r#"
        export const input = {
          task: {type:'string',minLength:1},
          note: {type:'string',optional:true},
          copies: {type:'integer',default:2},
          layout: {type:'object', optional:true, properties:{
            width:{type:'number'}, height:{type:'number', default:4}
          }},
        } as const
        export const options = {fast:{type:'boolean',default:false}} as const
        export const gives = {declared:{type:'string'}} as const
        export default function job(input, dice, settings) {
          return {input, settings, global:set, noDice:dice === undefined}
        }
    "#,
    )
    .unwrap();

    let list = client.call("scripts", json!({"cwd":client.folder.path()}));
    let listed: Value = serde_json::from_str(&texts(&list).0).unwrap();
    let job = &listed["scripts"][0];
    assert_eq!(job["required"], json!(["task"]), "{job}");
    assert_eq!(job["input"]["note"]["optional"], true);
    assert_eq!(job["input"]["copies"]["default"], 2);
    assert_eq!(job["options"]["fast"]["default"], false);
    assert_eq!(job["gives"], json!({"declared":{"type":"string"}}));

    for (args, expected) in [
        (json!({}), vec!["task", "string", "minLength"]),
        (json!({"task":null}), vec!["task", "string", "minLength"]),
        (json!({"task":false}), vec!["task", "string"]),
        (json!({"task":"go","note":42}), vec!["note", "string"]),
        (
            json!({"task":"go","layout":{}}),
            vec!["layout.width", "number"],
        ),
        (
            json!({"what":"go"}),
            vec!["what", "task", "note", "copies", "layout", "fast"],
        ),
    ] {
        let error = client.call("run_script", json!({"name":"job","args":args}));
        assert_eq!(error["isError"], true, "{error}");
        for word in expected {
            assert!(texts(&error).0.contains(word), "{error}");
        }
    }
    assert!(client.overview().get("scripts").is_none());
    let (error, _) = client.script_error("return await run('job', {task:null})");
    assert!(error.contains("Missing input `task`"), "{error}");

    for (args, input, fast) in [
        (json!({"task":"go"}), json!({"task":"go","copies":2}), false),
        (
            json!({"task":"go","fast":true,"copies":null,"note":null}),
            json!({"task":"go","copies":2}),
            true,
        ),
        (
            json!({"task":"go","note":"ok","copies":3,"layout":{"width":1,"extra":2}}),
            json!({"task":"go","note":"ok","copies":3,"layout":{"width":1,"height":4}}),
            false,
        ),
    ] {
        let expected =
            json!({"input":input,"settings":{"fast":fast},"global":{"fast":fast},"noDice":true});
        let task = client.start_script_with(json!({"name":"job","args":args}));
        assert_eq!(json_of(&client.wait(&task)), expected);
        let (nested, _) = client.script(&format!("return await run('job', {args})"));
        assert_eq!(nested, expected);
    }
}

#[test]
fn saved_input_and_option_names_must_be_distinct() {
    let mut client = saved_client();
    std::fs::write(
        client.folder.path().join("scripts/both.js"),
        r#"
        export const input = {task:{type:'string'}}
        export const options = {task:{type:'string',default:'go'}}
        export default function job() {}
    "#,
    )
    .unwrap();
    let (error, _) = client.script("return (await tools.scripts()).scripts[0].error");
    let reply = client.call("run_script", json!({"name":"both","args":{"task":"hello"}}));
    assert_eq!(reply["isError"], true, "{reply}");
    for message in [error.as_str().unwrap(), &texts(&reply).0] {
        assert!(
            message.contains("task") && message.contains("input") && message.contains("options"),
            "{message}"
        );
    }
}

#[path = "script_mcp.rs"]
mod script_mcp;

#[path = "hook_programs.rs"]
mod hook_programs;

#[test]
fn a_trace_has_the_source_calls_and_updates_in_order() {
    let mut client = Client::with_tasks();
    let source = r#"const status = show("starting")
const one = await ask({agent: "The fake", prompt: "count tokens"})
status.update({session: one.session})
const two = await ask({agent: "fake", prompt: "media a png"})
status.update(two.media[0])
return two.media[0]"#;
    let (picture, about) = client.script(source);
    let id = id_of(&about);
    let first = client.json("script_trace", json!({"id": id}));
    assert_eq!(first["source"], source);
    assert_eq!(first["source_hash"].as_str().unwrap().len(), 64);
    assert_eq!(first["state"], "finished");
    assert_eq!(first["next"], 7, "{first}");
    let entries = first["entries"].as_array().unwrap();
    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry["seq"], i + 1);
        assert!(entry.get("origin").is_none());
    }
    assert_eq!(first["origin"]["script"], id);
    assert_eq!(entries[0]["name"], "show");
    assert_eq!(entries[0]["line"], 1);
    assert_eq!(entries[0]["data"], "starting");
    assert!(entries[0]["visit"].is_number());
    assert_eq!(entries[0]["visit"], entries[3]["visit"]);
    assert!(entries[1]["step"].is_string());
    assert_eq!(entries[1]["step"], entries[2]["step"]);
    assert_eq!(entries[1]["name"], "ask");
    assert_eq!(entries[1]["input"]["prompt"], "count tokens");
    assert!(entries[1]["start"].is_string());
    assert!(entries[1].get("end").is_none());
    assert_eq!(entries[1]["id"], entries[2]["id"]);
    assert!(entries[2]["end"].is_string());
    assert_eq!(
        entries[2]["ask"],
        json!({
            "agent":"fake","model":"small","session":"session-1",
            "usage":{"input":1200,"output":100,"cache_read":1000,"cache_write":40}
        })
    );
    assert_eq!(entries[3]["id"], entries[0]["id"]);
    assert_eq!(entries[3]["line"], 3);
    assert_eq!(
        entries[3]["data"]["session"],
        entries[2]["result"]["session"]
    );
    assert!(entries[5]["ask"].get("usage").is_none());
    assert_eq!(entries[5]["result"]["media"][0], picture);
    assert_eq!(entries[6]["id"], entries[0]["id"]);
    assert_eq!(entries[6]["data"], picture);
    let tail = client.json("script_trace", json!({"id":id, "after":5}));
    assert!(tail.get("source").is_none() && tail.get("origin").is_none());
    assert!(tail.get("source_hash").is_none());
    assert_eq!(tail["entries"], json!(entries[5..]));
    let empty = client.json("script_trace", json!({"id":id,"after":7,"wait":60000}));
    assert_eq!(empty, json!({"next":7,"entries":[],"state":"finished"}));
}

#[test]
fn a_trace_keeps_caught_errors_and_links_children() {
    let mut client = Client::with_tasks();
    let (child, about) = client.script(
        r#"
        try { await ask({agent:"fake", prompt:"fail"}) } catch {}
        try { emit("turn_ended", 1) } catch {}
        return await tools.run_script({code:"show(null); return script"})
    "#,
    );
    let trace = client.json("script_trace", json!({"id":id_of(&about)}));
    let entries = &trace["entries"];
    assert_eq!(entries[1]["ask"]["session"], "session-1");
    assert!(
        entries[1]["error"]
            .as_str()
            .unwrap()
            .contains("out of quota")
    );
    assert_eq!(entries[2]["id"], entries[3]["id"]);
    assert!(entries[3]["error"].is_string());
    assert_eq!(entries[5]["run"]["script"], child);
    let trace = client.json("script_trace", json!({"id":child}));
    assert_eq!(trace["entries"][0]["name"], "show");
    assert_eq!(trace["entries"][0].get("data"), Some(&Value::Null));
    assert!(client.script_error("show()").0.contains("Nothing to show"));
}

#[test]
fn a_trace_links_control_points_and_omits_unknown_visits() {
    let mut client = Client::with_tasks();
    let (_, about) = client.script(
        "for (const n of [1,2]) { if (n === 2) { try { throw n } catch { show(n) } } }
         const f = n => show(n); await Promise.resolve(3).then(f); return true",
    );
    let trace = client.json("script_trace", json!({"id": id_of(&about)}));
    let entries = trace["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 5, "{trace}");
    for (entry, name) in entries.iter().zip(["round", "branch", "catch", "show"]) {
        assert_eq!(entry["name"], name);
        assert!(entry["step"].is_string());
        assert_eq!(entry["visit"], entries[0]["visit"]);
        assert_eq!(entry["parent"], 1);
    }
    assert_eq!(entries[4]["data"], 3);
    for field in ["visit", "parent", "step"] {
        assert!(entries[4].get(field).is_none());
    }
}

#[test]
fn a_visit_labels_a_lane_and_shortens_arguments() {
    let mut client = Client::with_tasks();
    let (_, about) = client.script(
        "function work(agent, text) { show(agent) }
         await Promise.resolve('codex').then(agent => work(agent,'x'.repeat(5000))); return true",
    );
    let trace = client.json("script_trace", json!({"id": id_of(&about)}));
    let entries = trace["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "{trace}");
    assert_eq!(entries[0]["via"], "inline");
    assert_eq!(entries[0]["args"], json!(["codex"]));
    assert_eq!(entries[1]["name"], "visit");
    assert_eq!(entries[1]["via"], "call");
    assert_eq!(entries[1]["function"], "work");
    assert_eq!(entries[1]["parent"], entries[0]["visit"]);
    assert_eq!(entries[1]["visit"], entries[2]["visit"]);
    assert_eq!(entries[1]["cut"], json!(["args[1]"]));
}
#[path = "prompt_programs.rs"]
mod prompt_programs;

#[test]
fn folders_copy_the_working_tree_and_trace_only_the_public_calls() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    std::fs::write(repo.join("a.txt"), "on disk").unwrap();
    std::fs::write(repo.join("sub/new name"), "untracked").unwrap();
    std::fs::write(repo.join("cancelled"), "ignored").unwrap();
    let (result, about) = client.script(
        r#"const dir = await folder({from: "project"})
const before = await dir.keep()
await ask({agent: "fake", cwd: dir.path, prompt: "edit"})
await dir.restore(before)
return {path: dir.path, before}"#,
    );
    let path = Path::new(result["path"].as_str().unwrap());
    assert!(path.starts_with(client.folder.path()));
    assert!(path.components().any(|c| c.as_os_str() == "run-folders"));
    assert!(path.join(".git").is_dir());
    for command in [
        &["log", "--format=%H"][..],
        &["symbolic-ref", "HEAD"],
        &["status", "--porcelain"],
        &["diff"],
    ] {
        assert_eq!(git(path, command), git(&repo, command));
    }
    assert!(git(path, &["remote"]).is_empty());
    assert_eq!(std::fs::read(path.join("a.txt")).unwrap(), b"on disk");
    assert_eq!(
        std::fs::read(path.join("sub/new name")).unwrap(),
        b"untracked"
    );
    assert!(!path.join("cancelled").exists());
    assert!(!path.join("new.txt").exists());
    assert_eq!(std::fs::read(repo.join("a.txt")).unwrap(), b"on disk");
    let trace = client.json("script_trace", json!({"id": id_of(&about)}));
    let entries = trace["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 8, "{trace}");
    for (i, name) in ["folder", "keep", "ask", "restore"].iter().enumerate() {
        let (start, end) = (&entries[i * 2], &entries[i * 2 + 1]);
        assert_eq!(start["name"], *name);
        assert_eq!(start["id"], end["id"]);
        assert_eq!(start["line"], i + 1, "{trace}");
        assert_eq!(end["line"], i + 1);
    }
    assert_eq!(entries[0]["input"], json!({"from": "project"}));
    assert_eq!(entries[1]["result"], json!({"path": path}));
    assert_eq!(entries[2]["input"], json!({"path": path}));
    assert!(result["before"].is_string());
    assert_eq!(entries[3]["result"], result["before"]);
    assert_eq!(
        entries[6]["input"],
        json!({"path":path, "id":result["before"]})
    );
    assert_eq!(entries[7]["result"], Value::Null);
}

#[test]
fn a_linked_worktree_brings_its_own_head_and_working_files() {
    let mut client = Client::with_tasks();
    let repo = repository(&client.folder);
    git(
        &repo,
        &["remote", "add", "origin", "https://example.invalid/project"],
    );
    let linked = client.folder.path().join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "feature/example",
            linked.to_str().unwrap(),
        ],
    );
    std::fs::write(linked.join("a.txt"), "second").unwrap();
    git(&linked, &["commit", "-am", "second"]);
    std::fs::write(linked.join("a.txt"), "staged").unwrap();
    git(&linked, &["add", "a.txt"]);
    std::fs::write(linked.join("a.txt"), "on disk").unwrap();
    std::fs::remove_file(linked.join("sub/a.txt")).unwrap();
    std::fs::write(linked.join("untracked"), "new").unwrap();
    std::fs::write(linked.join("cancelled"), "ignored").unwrap();
    let head = git(&linked, &["rev-parse", "HEAD"]);
    let (result, _) = client.script(r#"return (await folder({from:"linked"})).path"#);
    let path = Path::new(result.as_str().unwrap());
    assert!(path.join(".git").is_dir());
    assert!(!path.join(".git/objects/info/alternates").exists());
    assert!(git(path, &["remote"]).is_empty());
    assert_eq!(git(path, &["branch", "--show-current"]), "feature/example");
    assert_eq!(git(path, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git(path, &["rev-parse", "HEAD^"]),
        git(&repo, &["rev-parse", "HEAD"])
    );
    assert!(git(path, &["diff", "--cached"]).is_empty());
    assert_eq!(git(path, &["diff"]), git(&linked, &["diff", "HEAD"]));
    assert_eq!(std::fs::read(path.join("a.txt")).unwrap(), b"on disk");
    assert_eq!(std::fs::read(path.join("untracked")).unwrap(), b"new");
    assert!(!path.join("sub/a.txt").exists());
    assert!(!path.join("cancelled").exists());
    git(path, &["commit", "-am", "independent"]);
    assert_eq!(git(&linked, &["rev-parse", "HEAD"]), head);
    assert_eq!(worktrees(&repo).len(), 1);
}

#[test]
fn empty_states_have_the_same_id_but_each_folder_must_keep_its_own() {
    let mut client = Client::with_tasks();
    let (result, _) = client.script(
        r#"const a = await folder()
const b = await folder()
const one = await a.keep()
const error = await b.restore(one).catch(it => it.message)
const two = await b.keep()
await b.restore(two)
return {a: a.path, b: b.path, one, two, error}"#,
    );
    assert_ne!(result["a"], result["b"]);
    assert_eq!(result["one"], result["two"]);
    assert!(result["error"].as_str().unwrap().contains("another folder"));
    for key in ["a", "b"] {
        assert_eq!(
            std::fs::read_dir(result[key].as_str().unwrap())
                .unwrap()
                .count(),
            0
        );
    }
}

#[test]
fn a_new_server_recovers_a_crashed_servers_folders_and_leaves_live_ones_alone() {
    let home = folder();
    let create = |client: &mut Client| {
        let (path, _) = client.script("return (await folder()).path");
        PathBuf::from(path.as_str().unwrap())
    };
    let mut first = Client::start_in(&home, can_all(), &["--alone"]);
    let old = create(&mut first);
    let mut second = Client::start_in(&home, can_all(), &["--alone"]);
    let live = create(&mut second);
    assert!(old.is_dir());
    first.server.kill().unwrap();
    first.server.wait().unwrap();
    let mut third = Client::start_in(&home, can_all(), &["--alone"]);
    assert!(create(&mut third).is_dir());
    assert!(!old.exists());
    assert!(live.is_dir());
}

#[test]
fn empty_folders_need_no_git_and_project_copies_ignore_the_users_git_settings() {
    let home = folder();
    let mut missing = server(&home);
    missing.env("PATH", home.path());
    let mut client = Client::of(missing, &home, can_all());
    let (id, _) = client.script(
        "const dir = await folder(); const id = await dir.keep(); await dir.restore(id); return id",
    );
    assert_eq!(id.as_str().unwrap().len(), 64);
    repository(&home);

    let mut configured = server(&home);
    let config = home.path().join("bad.gitconfig");
    std::fs::write(&config, "invalid config [").unwrap();
    configured
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_INDEX_FILE", home.path().join("outside"))
        .env("GIT_AUTHOR_NAME", "")
        .env("GIT_COMMITTER_NAME", "");
    let mut client = Client::of(configured, &home, can_all());
    let (id, _) =
        client.script(r#"const dir = await folder({from:"project"}); return await dir.keep()"#);
    assert!(id.is_string());
    assert!(!home.path().join("outside").exists());
}

#[test]
fn a_script_can_wait_and_get_the_same_answer_as_an_event() {
    let mut client = Client::with_tasks();
    std::fs::write(client.folder.path().join("done"), "done").unwrap();
    let (found, _) = client.script(
        r#"
        const answer = await tools.wait_for({file:{path:"done"},timeout:5000,label:"build"})
        const ended = await event("wait_ended", it => it.id === answer.id, {timeout:3000})
        return {answer, ended}
    "#,
    );
    assert_eq!(found["answer"]["source"], "file");
    assert_eq!(
        found["ended"],
        json!({
            "name":"wait_ended", "id":found["answer"]["id"], "label":"build", "answer":found["answer"]
        })
    );
}

/// What comes into the inbox of a Claude Code session.
#[cfg(unix)]
fn inbox(path: &Path) -> Receiver<Value> {
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    let (tx, messages) = channel();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            for line in BufReader::new(connection.unwrap()).lines() {
                let _ = tx.send(serde_json::from_str(&line.unwrap()).unwrap());
            }
        }
    });
    messages
}

#[cfg(unix)]
#[test]
fn a_script_says_something_before_its_end() {
    let folder = folder();
    let socket = folder.path().join("inbox");
    let messages = inbox(&socket);
    let shared = Shared::start(&folder);
    let in_session = |name| {
        let mut server = server(&folder);
        server.env("CLAUDE_CODE_MESSAGING_SOCKET", &socket);
        let mut client = Client::of(server, &folder, can_all());
        client.name = name;
        client
    };
    let (mut client, mut codex) = (in_session("claude-code"), in_session("codex"));
    let task = client.start_script(
        r#"say("one is done")
        await tools.run_script({ code: 'say({ left: 2 })' })
        await event("go on")
        say("last")
        await event("go on")
        return 3"#,
    );
    let next = || {
        let message = messages.recv_timeout(PATIENCE).unwrap();
        assert_eq!(message["type"], "user");
        assert_eq!(message["message"]["role"], "user");
        let text = message["message"]["content"].as_str().unwrap();
        let (script, text) = text.split_once(" says, and goes on:\n").unwrap();
        (script.to_owned(), text.to_owned())
    };
    let (script, text) = next();
    assert_eq!(text, "one is done");
    assert_eq!(next(), (script.clone(), r#"{"left":2}"#.to_owned()));
    // Who only waits for it is not told, and nobody is told twice.
    let waits = client.start_script_with(json!({ "id": script }));
    client.script(r#"emit("go on")"#);
    assert_eq!(next(), (script, "last".to_owned()));
    // An agent in Claude's shell has the inbox in its environment, but it is not its own.
    codex.script(r#"say("for Codex")"#);
    client.script(r#"emit("go on")"#);
    for task in [task, waits] {
        let state = client.wait(&task);
        let (text, about) = texts(&state["result"]);
        assert_eq!(text, "3");
        assert!(
            about.ends_with("said while it ran:\none is done\n{\"left\":2}\nlast"),
            "{about}"
        );
    }
    assert_eq!(messages.try_recv().ok(), None);
    // A session that has ended is no reason to fail.
    std::fs::remove_file(&socket).unwrap();
    let (_, about) = client.script(r#"say("nobody there")"#);
    assert!(about.ends_with("\nnobody there"), "{about}");
    drop(shared);
}

#[test]
fn what_a_script_says_comes_with_the_result_elsewhere() {
    let mut client = Client::with_tasks();
    let (_, about) = client.script(r#"say("half of it")"#);
    assert!(about.ends_with("said while it ran:\nhalf of it"), "{about}");
    let error = |client: &mut Client, code: &str| client.script_error(code).0;
    for nothing in ["say('  ')", "say()"] {
        assert!(error(&mut client, nothing).contains("Nothing to say"));
    }
    let (_, about) = client.script("for (let i = 1; i <= 9; i++) say(i + 'x'.repeat(3000))");
    let (_, said) = about.split_once("said while it ran:\n").unwrap();
    assert!(
        said.starts_with("[4 earlier ones are left out]\n5x"),
        "{about}"
    );
    assert!(said.contains("\n9x"), "{about}");
    let long = error(&mut client, "say('x'.repeat(5000))");
    assert!(long.contains("4000 are the most"), "{long}");
    let often = error(&mut client, "for (let i = 0; i < 101; i++) say(i)");
    assert!(often.contains("100 times"), "{often}");
}
