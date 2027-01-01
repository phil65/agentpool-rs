use super::*;

fn call(client: &mut Client, tool: &str, args: Value) -> Value {
    let result = client.call(tool, args);
    assert_eq!(result["isError"], false, "{result}");
    serde_json::from_str(&texts(&result).0).unwrap()
}

#[test]
fn fork_at_an_announced_cursor_and_report_errors() {
    let mut client = Client::with_tasks();
    for agent in ["fake", "queues"] {
        let info = call(&mut client, "agent_info", json!({"agent":agent}));
        assert_eq!(info["agents"][0]["fork"], agent == "fake");
    }
    client.finish("mark", json!({}));
    client.finish("more", json!({"session":"session-1"}));
    let branch = client.finish("earlier", json!({"fork":"session-1","fork_cursor":"first"}));
    assert_eq!(branch.0, "earlier (prompt 2, small, edit)");
    assert_eq!(branch.1, "session: session-2");
    for (args, reason) in [
        (json!({"fork":"missing"}), "no such session"),
        (json!({"agent":"queues","fork":"x"}), "can't fork"),
        (json!({"fork":"x","session":"y"}), "leave out"),
        (json!({"fork_cursor":"x"}), "needs a session"),
        (
            json!({"fork":"session-1","fork_cursor":"bad"}),
            "no known fork point",
        ),
    ] {
        let failure = client.failure("bad", args);
        assert!(failure.contains(reason), "{failure}");
    }
}
