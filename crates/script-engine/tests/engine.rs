use std::sync::mpsc;
use std::time::Duration;

use anyhow::bail;
use futures_lite::future::block_on;
use script_engine::{Bindings, Cancellation, Event, Log, Outcome, Prelude, prepare};
use serde_json::{Value, json};

fn run(code: &str, host: Bindings) -> Outcome {
    let program = prepare(code.into(), host).unwrap();
    block_on(
        program
            .start("test".into(), Cancellation::default(), block_on)
            .unwrap(),
    )
}

fn fake_host() -> Bindings {
    let mut host = Bindings::new(|_| {});
    host.prelude = Prelude::compile(
        "helpers",
        r#"
        return {echo: async x => await __echo(x, twice(x.n))}
    "#,
    )
    .unwrap();
    host.constants.push(("data".into(), json!({"n": 3})));
    host.function("twice", |args| Ok(json!(2 * args[0].as_i64().unwrap())));
    host.async_function("__echo", |args| async move { Ok(Value::Array(args)) });
    host
}

#[test]
fn each_host_supplies_its_own_functions_helpers_and_constants() {
    let first = fake_host();
    let mut second = Bindings::new(|_| {});
    second.prelude = Prelude::compile("helpers", "return {echo: () => 'second'}").unwrap();
    let code = "return [echo(), typeof twice, typeof __echo, typeof data]";
    let Outcome::Finished(value) = run(code, second) else {
        panic!("second host failed")
    };
    assert_eq!(
        value,
        json!(["second", "undefined", "undefined", "undefined"])
    );
    let code = "const input: {n:number} = data; return await echo(input)";
    let Outcome::Finished(value) = run(code, first) else {
        panic!("first host failed")
    };
    assert_eq!(value, json!([{"n":3}, 6]));
}

#[test]
fn async_calls_keep_the_first_argument_even_when_hosts_share_helpers() {
    let prelude = Prelude::compile("helpers", "return {version: 1}").unwrap();
    for (name, other) in [("one", "two"), ("two", "one")] {
        let mut host = Bindings::new(|_| {});
        host.prelude = prelude.clone();
        host.async_function(name, |args| async move { Ok(Value::Array(args)) });
        let source = format!("return [await {name}('first', version), typeof {other}]");
        let outcome = run(&source, host);
        let Outcome::Finished(value) = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(value, json!([["first", 1], "undefined"]));
    }
}

#[test]
fn syntax_errors_are_reported_before_start() {
    let result = prepare("const a = 1\nreturn a +".into(), fake_host());
    let Err(error) = result else {
        panic!("accepted invalid code")
    };
    assert!(error.to_string().contains("> 2 | return a +"), "{error}");
}

#[test]
fn an_async_failure_points_to_the_call_and_reaches_the_host() {
    let (send, receive) = mpsc::channel();
    let mut host = Bindings::new(move |event| {
        if let Event::CallFailed(message) = event {
            send.send(message.to_owned()).unwrap();
        }
    });
    host.prelude =
        Prelude::compile("helpers", "return {fail: async () => await __fail()}").unwrap();
    host.async_function("__fail", |_| async { bail!("broken") });
    let outcome = run(
        "const all = [1].map(() =>\n  fail())\nawait Promise.all(all)",
        host,
    );
    let Outcome::Failed(error) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(receive.try_recv().unwrap(), "broken");
    assert!(error.contains("> 2 |   fail()"), "{error}");
    assert!(!error.contains("helpers:"), "{error}");
    assert!(!error.contains("<host calls>"), "{error}");
}

#[test]
fn cancellation_drops_pending_host_work() {
    let (started, ready) = mpsc::channel();
    let (dropped, done) = mpsc::channel::<()>();
    let mut host = Bindings::new(|_| {});
    host.async_function("wait", move |_| {
        let started = started.clone();
        let dropped = dropped.clone();
        async move {
            started.send(()).unwrap();
            let _guard = dropped;
            std::future::pending().await
        }
    });
    let program = prepare("await wait()".into(), host).unwrap();
    let cancel = Cancellation::default();
    let run = program
        .start("waiting".into(), cancel.clone(), block_on)
        .unwrap();
    let limit = Duration::from_secs(5);
    ready.recv_timeout(limit).unwrap();
    cancel.cancel();
    assert!(matches!(block_on(run), Outcome::Cancelled));
    assert_eq!(
        done.recv_timeout(limit),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn cancellation_reaches_the_waiter_even_when_a_call_is_blocked() {
    let (started, ready) = mpsc::channel();
    let (release, blocked) = async_channel::bounded::<()>(1);
    let mut host = Bindings::new(|_| {});
    host.function("block", move |_| {
        started.send(()).unwrap();
        let _ = blocked.recv_blocking();
        Ok(Value::Null)
    });
    let program = prepare("block()".into(), host).unwrap();
    let cancel = Cancellation::default();
    let run = program
        .start("blocked".into(), cancel.clone(), block_on)
        .unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    cancel.cancel();
    // The result should already be available without waiting for the engine thread.
    let result = block_on(futures_lite::future::poll_once(run));
    release.close();
    assert!(matches!(result, Some(Outcome::Cancelled)));
}

#[test]
fn log_keeps_the_tail_and_truncates_at_character_boundaries() {
    let mut log = Log::default();
    for _ in 0..5 {
        log.add(&"a".repeat(4000));
    }
    log.add(&"€".repeat(1500));
    assert!(log.text().starts_with("[3 earlier lines are left out]"));
    assert!(
        log.last()
            .unwrap()
            .ends_with("[cut off here: 4500 bytes in all]")
    );
}

#[test]
fn tracing_pairs_both_kinds_of_calls_through_helpers() {
    let (send, received) = mpsc::channel();
    let mut host = Bindings::traced(move |event| {
        let item = match event {
            Event::CallStarted {
                id,
                name,
                site,
                args,
                visit,
                parent,
                step,
            } => {
                assert!(visit.is_none() && parent.is_none() && step.is_none());
                json!([id, name, site, args])
            }
            Event::CallEnded {
                id,
                result: Ok(value),
            } => json!([id, value]),
            Event::CallEnded {
                id,
                result: Err(error),
            } => json!([id, error]),
            _ => return,
        };
        send.send(item).unwrap();
    });
    host.prelude = Prelude::compile(
        "helpers",
        "return {read: x => __read(x), fail: () => __fail()}",
    )
    .unwrap();
    host.function("__read", |args| Ok(args[0].clone()));
    host.async_function_with_id("__fail", |id, _| async move { bail!("broken {id}") });
    let outcome = run(
        "const x = read('first');\ntry { await fail() } catch {}\nreturn x",
        host,
    );
    assert!(matches!(outcome, Outcome::Finished(value) if value == "first"));
    let entries: Vec<_> = received.try_iter().collect();
    assert_eq!(
        json!(entries),
        json!([
            [1, "__read", [1, 11], ["first"]],
            [1, "first"],
            [2, "__fail", [2, 13], []],
            [2, "broken 2"]
        ])
    );
}
