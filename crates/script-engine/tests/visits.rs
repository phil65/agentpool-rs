use std::sync::mpsc;

use anyhow::bail;
use futures_lite::future::block_on;
use script_engine::{Bindings, Cancellation, Event, Outcome, Prelude, prepare_with_visits, saved};
use serde_json::{Value, json};

fn trace(code: &str, source: &str) -> (Outcome, Vec<Value>) {
    let (send, received) = mpsc::channel();
    let mut host = Bindings::traced(move |event| {
        let item = match event {
            Event::Source { source_hash } => json!({"hash":source_hash}),
            Event::Visit {
                point,
                function,
                via,
                args,
            } => {
                json!({"name":"visit","function":function,"via":via,"args":args,
                    "at":point.site,"visit":point.visit,"parent":point.parent,"step":point.step})
            }
            Event::CallStarted {
                name,
                site,
                args,
                visit,
                parent,
                step,
                ..
            } => {
                json!({"name":name,"at":site,"args":args,"visit":visit,"parent":parent,"step":step})
            }
            Event::Branch(point) | Event::Round(point) | Event::Catch(point) => {
                let name = match event {
                    Event::Branch(_) => "branch",
                    Event::Round(_) => "round",
                    _ => "catch",
                };
                json!({"name":name,"at":point.site,"visit":point.visit,"parent":point.parent,"step":point.step})
            }
            _ => return,
        };
        send.send(item).unwrap();
    });
    host.prelude = Prelude::compile(
        "helpers",
        "return {later: f => Promise.resolve(7).then(f), both:x=>[see(x),see(x)]}",
    )
    .unwrap();
    host.constants.push(("args".into(), json!({"n": 5})));
    host.constants.push(("set".into(), json!({})));
    host.function("see", |args| Ok(json!(args)));
    host.async_function("pause", |_| async { Ok(Value::Null) });
    host.function("fail", |_| bail!("broken"));
    let program = prepare_with_visits(code.into(), source.into(), host).unwrap();
    let outcome = block_on(
        program
            .start("test".into(), Cancellation::default(), block_on)
            .unwrap(),
    );
    (outcome, received.try_iter().collect())
}

fn inline(code: &str) -> Vec<Value> {
    all(code)
        .into_iter()
        .filter(|e| e["name"] != "visit")
        .collect()
}

fn all(code: &str) -> Vec<Value> {
    let (outcome, entries) = trace(code, code);
    assert!(matches!(outcome, Outcome::Finished(_)), "{outcome:?}");
    entries.into_iter().skip(1).collect()
}

#[test]
fn three_parallel_invocations_keep_their_own_visit_across_await() {
    let entries = inline(
        "async function work(n: number) { see(n); await pause(n); see(n) }
        await Promise.all([work(1), work(2), work(3)]); return see(0)",
    );
    let root = &entries.last().unwrap()["visit"];
    assert!(root.is_number());
    let mut visits = Vec::new();
    for n in 1..=3 {
        let pair: Vec<_> = entries.iter().filter(|e| e["args"] == json!([n])).collect();
        assert_eq!(pair.len(), 3);
        assert_eq!(pair[0]["parent"], *root);
        assert!(pair.iter().all(|e| e["visit"] == pair[0]["visit"]));
        assert!(pair[0]["visit"].is_number() && !visits.contains(&pair[0]["visit"]));
        visits.push(pair[0]["visit"].clone());
    }
}

#[test]
fn columns_are_utf16_and_steps_are_structural_and_repeatable() {
    let text = "see('🙂'); see(see(2));";
    let entries = inline(text);
    assert_eq!(entries, inline(text));
    assert_eq!(entries[0]["at"], json!([1, 1]));
    assert_eq!(entries[1]["at"], json!([1, 16]));
    assert_eq!(entries[2]["at"], json!([1, 12]));
    assert!(entries[0]["step"].is_string());
    assert_ne!(entries[0]["step"], entries[2]["step"]);
    assert_ne!(entries[1]["step"], entries[2]["step"]);
    assert_eq!(entries[0]["step"], inline(&format!("\n{text}"))[0]["step"]);
}

#[test]
fn only_rounds_with_traced_work_are_materialized() {
    let entries = inline(
        "for (let i=0; i<10000; ++i) {
        if (i===1 || i===9999) { see(i); see(i) }
    } return 1",
    );
    assert_eq!(entries.len(), 8, "{entries:?}");
    for group in entries.as_chunks::<4>().0 {
        assert_eq!(group[0]["name"], "round");
        assert_eq!(group[1]["name"], "branch");
        for entry in &group[1..] {
            assert_eq!(entry["visit"], group[0]["visit"]);
        }
    }
    assert_ne!(entries[0]["visit"], entries[4]["visit"]);
    assert_eq!(entries[0]["step"], entries[4]["step"]);
    assert!(inline("let s=0; for(let i=0;i<10000;++i) s+=i; return s").is_empty());
}

#[test]
fn an_error_points_inside_the_original_function() {
    let code = "function f() { see(1); fail() }\nf()";
    let (outcome, entries) = trace(code, code);
    let Outcome::Failed(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(error.contains("<program>:1:24"), "{error}");
    assert!(
        error.contains("> 1 | function f() { see(1); fail() }"),
        "{error}"
    );
    assert_eq!(entries[3]["at"], json!([1, 24]));
}

#[test]
fn early_return_and_catch_do_not_change_the_next_caller() {
    let entries = inline(
        "function f(n) { if (n) return see(n); try { fail() } catch { see(2) } }
        f(1); f(0); return see(3)",
    );
    assert_eq!(entries[0]["name"], "branch");
    assert_eq!(entries[3]["name"], "catch");
    assert_eq!(entries[3]["visit"], entries[4]["visit"]);
    assert_ne!(entries[1]["visit"], entries[4]["visit"]);
    assert_eq!(entries[1]["parent"], entries[5]["visit"]);
    assert_eq!(entries[4]["parent"], entries[5]["visit"]);
}

#[test]
fn a_named_callback_passed_on_has_no_parent() {
    let entries = inline(
        "const f = (x: number) => see(x); f(1);
        await Promise.resolve(2).then(f); await later(f);
        [3].map(f); return see(4)",
    );
    assert!(entries[0]["parent"].is_number());
    for e in &entries[1..4] {
        assert!(
            e["visit"].is_null() && e["parent"].is_null() && e["step"].is_null(),
            "{e}"
        );
    }
    assert_eq!(entries[4]["visit"], entries[0]["parent"]);
}

#[test]
fn saved_typescript_uses_the_file_for_positions_and_hash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.ts");
    let source = "export  default  (x: {n:number}) => see(x.n)";
    std::fs::write(&path, source).unwrap();
    let program = saved::read(&path).unwrap();
    let (outcome, entries) = trace(&program.code, source);
    assert!(matches!(outcome, Outcome::Finished(value) if value == json!([5])));
    assert_eq!(
        entries[2]["at"],
        json!([1, source.find("see").unwrap() + 1])
    );
    assert!(entries[1]["parent"].is_number());
    assert_ne!(
        entries[0]["hash"],
        trace(&program.code, &program.code).1[0]["hash"]
    );
    assert_eq!(entries[0]["hash"].as_str().unwrap().len(), 64);
}

#[test]
fn generated_bindings_are_private_even_with_escaped_names() {
    let entries = inline(
        r#"const $v0_f0 = 7, \u0024v1_probe = 8;
        function f() { return see($v0_f0, $v1_probe, typeof $v0_probe, typeof $v2_probe, typeof __host0) } return f()"#,
    );
    assert_eq!(
        entries[0]["args"],
        json!([7, 8, "undefined", "undefined", "undefined"])
    );
    assert!(entries[0]["parent"].is_number());
}

#[test]
fn computed_module_names_cannot_reach_the_private_probe() {
    let code = r#"const load = require;
        try { load("$v0_" + "probe"); return see(true) }
        catch { return see(false) }"#;
    let entries = inline(code);
    assert_eq!(entries[0]["args"], json!([false]));
    assert!(entries[0]["visit"].is_null());
}

#[test]
fn visits_without_registered_functions_need_no_boot_module() {
    let code = "function f(x) { return x } return f(123)";
    let program = prepare_with_visits(code.into(), code.into(), Bindings::traced(|_| {})).unwrap();
    let result = block_on(
        program
            .start("test".into(), Cancellation::default(), block_on)
            .unwrap(),
    );
    assert!(matches!(result, Outcome::Finished(value) if value == 123));
}

#[test]
fn mapped_lanes_keep_their_parent_round_and_visit() {
    let events = all(r#"async function build(agent, task) {
        for (const n of [1]) { see(agent, n) }
        await pause(agent);
        see(agent);
    }
    await Promise.all(["a","b","c"].map(agent => build(agent, "test")));
    return true"#);
    let mut ids = Vec::new();
    for agent in ["a", "b", "c"] {
        let lane = events
            .iter()
            .find(|e| e["via"] == "inline" && e["args"] == json!([agent]))
            .unwrap();
        assert_eq!(lane["parent"], 1);
        let build = events
            .iter()
            .find(|e| e["function"] == "build" && e["parent"] == lane["visit"])
            .unwrap();
        assert_eq!(build["via"], "call");
        assert_eq!(build["args"], json!([agent, "test"]));
        assert_eq!(build["at"][0], 6);
        for id in [&lane["visit"], &build["visit"]] {
            assert!(id.is_number() && !ids.contains(id));
            ids.push(id.clone());
        }
        let round = events
            .iter()
            .find(|e| e["name"] == "round" && e["parent"] == build["visit"])
            .unwrap();
        for (name, args, visit) in [
            ("see", json!([agent, 1]), &round["visit"]),
            ("pause", json!([agent]), &build["visit"]),
            ("see", json!([agent]), &build["visit"]),
        ] {
            let call = events
                .iter()
                .find(|e| e["name"] == name && e["args"] == args)
                .unwrap();
            assert_eq!(call["visit"], *visit);
        }
    }
}

#[test]
fn nested_maps_and_delayed_inline_callbacks_keep_the_creating_visit() {
    let events = all("await Promise.all([1,2].map(a => Promise.all([3,4].map(b =>
        Promise.resolve(a+b).then(x => see(x)))))); return true");
    let visits = events
        .iter()
        .filter(|e| e["name"] == "visit")
        .collect::<Vec<_>>();
    assert_eq!(visits.len(), 10, "{events:?}");
    assert!(visits.iter().all(|e| e["via"] == "inline"));
    for call in events.iter().filter(|e| e["name"] == "see") {
        let find = |id: &Value| *visits.iter().find(|e| e["visit"] == *id).unwrap();
        let then = find(&call["visit"]);
        let inner = find(&then["parent"]);
        let outer = find(&inner["parent"]);
        assert_eq!(outer["parent"], 1);
        assert_eq!(call["args"], then["args"]);
        assert_eq!(
            call["args"][0],
            inner["args"][0].as_i64().unwrap() + outer["args"][0].as_i64().unwrap()
        );
    }
}

#[test]
fn different_calls_of_one_helper_have_distinct_starting_steps() {
    let events = all("const f = x => see(x); f(1); f(2);");
    assert_eq!(events.len(), 4);
    for (index, column) in [(0, 24), (2, 30)] {
        let v = &events[index];
        assert_eq!(v["function"], "f");
        assert_eq!(v["via"], "call");
        assert_eq!(v["at"], json!([1, column]));
        assert_eq!(v["visit"], events[index + 1]["visit"]);
    }
    assert_ne!(events[0]["step"], events[2]["step"]);
    assert_eq!(events[1]["step"], events[3]["step"]);
}

#[test]
fn untraced_helpers_stay_silent_and_capture_never_calls_user_code() {
    let events = all(
        "let reads=0; const x={get value(){ reads++; return 0 }}; const cycle=new Map(); cycle.set('self',cycle);
        function f(a, log) { if (log) see(1) }
        for(let i=0;i<10000;++i) f(x,false);
        f(x,true); f(cycle,true); f(()=>1,true); f({x:[1]},true);
        return see(reads)",
    );
    assert_eq!(events.last().unwrap()["args"], json!([0]));
    let visits = events
        .iter()
        .filter(|e| e["name"] == "visit")
        .collect::<Vec<_>>();
    assert_eq!(visits.len(), 4);
    assert!(visits[..3].iter().all(|v| v["args"].is_null()));
    assert_eq!(visits[3]["args"], json!([{"x":[1]},true]));
}

#[test]
fn a_visit_precedes_its_first_observed_call_and_complex_parameters_are_omitted() {
    let events = all("function f({n}) { pause(n); see(n) } f({n:1}); return true");
    assert_eq!(events[0]["name"], "visit");
    assert!(events[0]["args"].is_null());
    assert_eq!(events[0]["visit"], events[1]["visit"]);
}

#[test]
fn one_helper_can_make_two_host_calls_at_the_same_program_site() {
    let events = all("function f() { return both(3) } return f()");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["name"], "visit");
    assert_eq!(events[0]["visit"], events[1]["visit"]);
    assert_eq!(events[1], events[2]);
}

#[test]
fn saved_entry_binding_is_fresh_and_not_a_lane_label() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.js");
    let source = "const __main = 7; export default () => see(__main)";
    std::fs::write(&path, source).unwrap();
    let program = saved::read(&path).unwrap();
    let (result, entries) = trace(&program.code, source);
    assert!(matches!(result,Outcome::Finished(value) if value == json!([7])));
    assert_eq!(entries[1]["via"], "entry");
    assert!(entries[1]["function"].is_null());
    assert_eq!(
        entries[2]["at"],
        json!([1, source.find("see").unwrap() + 1])
    );
}
