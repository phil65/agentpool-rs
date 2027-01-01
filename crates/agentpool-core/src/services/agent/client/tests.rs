//! Unit and in-process `Channel::duplex()` ACP v2 protocol tests.

use agent_client_protocol::v2::schema::{
    AuthMethod, AvailableCommand, AvailableCommandInput, CompactionStatus, ElicitationAction,
    ElicitationMode, ElicitationPropertySchema, ForkSessionRequest, McpServer, NewSessionRequest,
    PlanEntryPriority, PlanEntryStatus, PlanUpdateContent, ReplayFrom, RequestPermissionSubject,
    ResumeSessionRequest, SessionConfigKind, SessionConfigOption, SessionInfo, StateUpdate,
    ToolCallStatus, ToolCallUpdate,
};
use base64::Engine as _;

use super::convert::convert_mcp_servers;
use super::*;
use crate::services::agent::messages::{
    AuthMethodKindUi, ConfigOptionKindUi, McpServerConfig, SessionActivity, TokenUsageBreakdown,
};

#[test]
fn initial_model_is_sent_on_session_setup_only_when_advertised() {
    let setup = SessionSetupOptions {
        initial_config_options: vec![("model".into(), serde_json::json!("chosen-model"))],
        ..Default::default()
    };
    let bridge = McpAcpBridge::new();
    let mut caps = SessionCapabilitiesInfo::default();
    let cwd = std::path::Path::new("/tmp");

    let unsupported = super::convert::build_new_session_request(cwd, &setup, &caps, &bridge);
    assert!(unsupported.config_options.is_empty());

    caps.can_session_options = true;
    let new = super::convert::build_new_session_request(cwd, &setup, &caps, &bridge);
    assert_eq!(
        serde_json::to_value(&new).unwrap()["configOptions"][0],
        serde_json::json!({"configId": "model", "type": "id", "value": "chosen-model"})
    );

    let resume =
        super::convert::build_resume_session_request("sid", cwd, None, &setup, &caps, &bridge);
    assert_eq!(
        serde_json::to_value(&resume).unwrap()["configOptions"][0],
        serde_json::json!({"configId": "model", "type": "id", "value": "chosen-model"})
    );
}

#[test]
fn picker_connection_waits_for_model_before_first_session() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, InitializeResponse, ListSessionsResponse, NewSessionResponse,
        QuotaCapabilities, QuotaMeter, QuotaPool, QuotaStatusRequest, QuotaStatusResponse,
        QuotaStatusUpdateNotification, SessionCapabilities, SessionOptionsCapabilities,
        SessionOptionsRequest, SessionOptionsResponse,
    };

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let created_cb = Arc::clone(&created);
        let chosen = Arc::new(Mutex::new(None::<serde_json::Value>));
        let chosen_cb = Arc::clone(&chosen);
        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("picker-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("Picker", "1"),
                            )
                            .capabilities(
                                AgentCapabilities::new()
                                    .quota(QuotaCapabilities::new())
                                    .session(
                                        SessionCapabilities::new()
                                            .options(SessionOptionsCapabilities::new()),
                                    ),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: QuotaStatusRequest,
                                responder: Responder<QuotaStatusResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(QuotaStatusResponse::new(vec![QuotaPool::new(
                            "plan",
                            vec![
                                QuotaMeter::new("five-hour")
                                    .label("5h limit".to_string())
                                    .used_percent(42.0),
                            ],
                        )]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: SessionOptionsRequest,
                                responder: Responder<SessionOptionsResponse>,
                                cx: ConnectionTo<Client>| {
                        responder.respond(SessionOptionsResponse::new())?;
                        cx.send_notification(QuotaStatusUpdateNotification::new(vec![
                            QuotaPool::new(
                                "plan",
                                vec![QuotaMeter::new("five-hour").used_percent(67.0)],
                            ),
                        ]))?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        created_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        *chosen_cb.lock().unwrap() = Some(serde_json::to_value(&req).unwrap());
                        responder.respond(NewSessionResponse::new(SessionId::new("picker-session")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let setup = SessionSetupOptions {
            defer_initial_session: true,
            ..Default::default()
        };
        let cwd = std::env::temp_dir();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_transport,
                "picker-agent",
                Vec::new(),
                cwd,
                setup,
                &req_rx,
                &ev_tx,
            )
            .await
        });
        let mut initialized = false;
        let mut quota = false;
        while !initialized || !quota {
            match ev_rx.recv().await.unwrap() {
                AgentEvent::Initialized { capabilities, .. } => {
                    assert!(capabilities.can_quota);
                    initialized = true;
                }
                AgentEvent::QuotaUpdated(pools) => {
                    assert_eq!(pools[0].meters[0].used_percent, Some(42.0));
                    quota = true;
                }
                _ => {}
            }
        }
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 0);

        req_tx
            .send(AgentRequest::QuerySessionOptions {
                cwd: std::env::temp_dir(),
                additional_directories: vec![],
                session_id: None,
            })
            .await
            .unwrap();
        let mut options = false;
        let mut updated_quota = false;
        while !options || !updated_quota {
            match ev_rx.recv().await.unwrap() {
                AgentEvent::SessionOptionsLoaded { .. } => options = true,
                AgentEvent::QuotaUpdated(pools) => {
                    assert_eq!(pools[0].meters[0].used_percent, Some(67.0));
                    updated_quota = true;
                }
                _ => {}
            }
        }
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 0);

        let setup = SessionSetupOptions {
            initial_config_options: vec![("model".into(), serde_json::json!("selected"))],
            ..Default::default()
        };
        req_tx
            .send(AgentRequest::NewSession {
                cwd: None,
                setup,
                delegation_id: None,
            })
            .await
            .unwrap();
        loop {
            if matches!(
                ev_rx.recv().await.unwrap(),
                AgentEvent::SessionCreated { .. }
            ) {
                break;
            }
        }
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            chosen.lock().unwrap().as_ref().unwrap()["configOptions"][0]["value"],
            "selected"
        );
        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn the_quota_can_be_asked_for_again() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, InitializeResponse, QuotaCapabilities, QuotaMeter, QuotaPool,
        QuotaStatusRequest, QuotaStatusResponse, SessionCapabilities, SessionOptionsCapabilities,
    };

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let agent_task = smol::spawn(async move {
            let mut asked = 0;
            let _ = Agent
                .v2()
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let info = Implementation::new("Quota", "1");
                        // With this, the client opens no session at the start.
                        let sessions =
                            SessionCapabilities::new().options(SessionOptionsCapabilities::new());
                        let capabilities = AgentCapabilities::new()
                            .quota(QuotaCapabilities::new())
                            .session(sessions);
                        responder.respond(
                            InitializeResponse::new(ProtocolVersion::V2, info)
                                .capabilities(capabilities),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: QuotaStatusRequest,
                                responder: Responder<QuotaStatusResponse>,
                                _cx: ConnectionTo<Client>| {
                        asked += 1;
                        if asked > 2 {
                            return responder
                                .respond_with_error(agent_client_protocol::Error::internal_error());
                        }
                        let meter = QuotaMeter::new("week").used_percent(f64::from(asked));
                        let pool = QuotaPool::new("plan", vec![meter]);
                        responder.respond(QuotaStatusResponse::new(vec![pool]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let setup = SessionSetupOptions {
            defer_initial_session: true,
            ..Default::default()
        };
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_transport,
                "quota-agent",
                Vec::new(),
                std::env::temp_dir(),
                setup,
                &req_rx,
                &ev_tx,
            )
            .await
        });
        let used = |pools: &[QuotaPoolUi]| pools[0].meters[0].used_percent;
        let told = async || loop {
            if let AgentEvent::QuotaUpdated(pools) = ev_rx.recv().await.unwrap() {
                break used(&pools);
            }
        };
        let ask = async || {
            let (reply, answer) = async_channel::bounded(1);
            let request = AgentRequest::QueryQuota { reply };
            req_tx.send(request).await.unwrap();
            answer.recv().await.unwrap()
        };
        // The first is asked for by the worker itself.
        assert_eq!(told().await, Some(1.0));
        assert_eq!(used(&ask().await.unwrap()), Some(2.0));
        assert_eq!(told().await, Some(2.0));
        assert!(ask().await.is_err());
        client_task.cancel().await;
        agent_task.cancel().await;
    });
}

fn unwrap_session_event(ev: &AgentEvent) -> &AgentEvent {
    match ev {
        AgentEvent::SessionEvent { event, .. } => event.as_ref(),
        other => other,
    }
}

use agent_client_protocol::v2::schema::{
    AgentMessage, AuthMethodAgent, AuthMethodTerminal, ContentChunk, IdleStateUpdate, MessageId,
    RunningStateUpdate, StopReason, ToolCallId,
};

#[test]
fn test_v2_session_updates_map_to_events() {
    let mut events = Vec::new();
    let mut emit = |ev| events.push(ev);

    handle_session_update(
        "s1",
        SessionUpdate::StateUpdate(StateUpdate::Running(RunningStateUpdate::new())),
        &mut emit,
    );
    handle_session_update(
        "s1",
        SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new("Hello ")),
            MessageId::new("m1"),
        )),
        &mut emit,
    );
    handle_session_update(
        "s1",
        SessionUpdate::AgentMessage(
            AgentMessage::new(MessageId::new("m1"))
                .content(vec![ContentBlock::Text(TextContent::new("Hello world"))]),
        ),
        &mut emit,
    );
    handle_session_update(
        "s1",
        SessionUpdate::ToolCallUpdate(
            ToolCallUpdate::new(ToolCallId::new("tc1"))
                .title("Read file")
                .status(ToolCallStatus::InProgress),
        ),
        &mut emit,
    );
    handle_session_update(
        "s1",
        SessionUpdate::StateUpdate(StateUpdate::Idle(
            IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
        )),
        &mut emit,
    );

    let mut iter = events.into_iter();
    assert!(matches!(
        iter.next().unwrap(),
        AgentEvent::SessionState(SessionActivity::Running)
    ));
    assert!(matches!(
        iter.next().unwrap(),
        AgentEvent::AgentMessageChunk { message_id, text } if message_id == "m1" && text == "Hello "
    ));
    assert!(matches!(
        iter.next().unwrap(),
        AgentEvent::AgentMessagePatch {
            message_id,
            content: FieldPatch::Set(text)
        } if message_id == "m1" && text == "Hello world"
    ));
    assert!(matches!(
        iter.next().unwrap(),
        AgentEvent::ToolCallUpdate {
            id,
            title: FieldPatch::Set(title),
            status: FieldPatch::Set(status),
            ..
        } if id == "tc1" && title == "Read file" && status == "running"
    ));
    assert!(matches!(
        iter.next().unwrap(),
        AgentEvent::SessionState(SessionActivity::Idle {
            stop_reason: Some(_)
        })
    ));
}

#[test]
fn test_whole_agent_message_keeps_the_order_of_text_and_images() {
    use agent_client_protocol::v2::schema::{AgentMessage, ImageContent};

    let text = |t: &str| ContentBlock::Text(TextContent::new(t));
    let image = || ContentBlock::Image(ImageContent::new("AAAA", "image/png"));
    let events = |content: Vec<ContentBlock>| {
        let mut out = Vec::new();
        let msg = AgentMessage::new("m").content(content);
        handle_session_update("s", SessionUpdate::AgentMessage(msg), &mut |ev| {
            out.push(match ev {
                AgentEvent::AgentMessagePatch {
                    content: FieldPatch::Set(t),
                    ..
                } => format!("set {t}"),
                AgentEvent::AgentMessagePatch {
                    content: FieldPatch::Clear,
                    ..
                } => "clear".into(),
                AgentEvent::AgentMessageChunk { text, .. } => format!("add {text}"),
                AgentEvent::AgentImageChunk { .. } => "image".into(),
                other => format!("{other:?}"),
            });
        });
        out
    };
    assert_eq!(
        events(vec![
            text("Be"),
            text("fore"),
            image(),
            text("After"),
            image()
        ]),
        ["set Before", "image", "add After", "image"]
    );
    assert_eq!(
        events(vec![image(), text("x")]),
        ["clear", "image", "add x"]
    );
    assert_eq!(events(vec![]), ["set "]);
}

#[test]
fn an_image_of_a_tool_call_comes_beside_it_and_is_only_named_in_it() {
    use serde_json::json;

    use crate::services::agent::ToolCallBlock;
    use crate::thread::AcpThread;

    let image = json!({ "type": "image", "data": "AAAA", "mimeType": "image/png" });
    let content = json!({ "type": "content", "content": image });
    let long = "AAAA".repeat(20_000);
    let whole = json!({
        "sessionUpdate": "tool_call_update", "toolCallId": "c", "content": [content],
        "rawOutput": {
            "id": "AAAA", "result": [long, format!("data:image/png;base64,{long}")],
            "text": "a word ".repeat(20_000),
        },
    });
    let chunk = json!({
        "sessionUpdate": "tool_call_content_chunk", "toolCallId": "c", "content": content,
    });
    let mut thread = AcpThread::new();
    let mut found = Vec::new();
    for update in [whole, chunk] {
        let update: SessionUpdate = serde_json::from_value(update).unwrap();
        handle_session_update("s", update, &mut |event| {
            thread.apply_event(&event);
            if let AgentEvent::ToolCallMedia { id, data } = event {
                found.push((id, data));
            }
        });
    }
    let expected = ("c".to_owned(), vec!["AAAA".to_owned()]);
    assert_eq!(found, [expected.clone(), expected]);
    let call = thread.tool_call("c").unwrap();
    let ToolCallBlock::Text(text) = &call.blocks[0] else {
        panic!("{call:?}");
    };
    assert!(text.starts_with("[image: image/png]"), "{text}");
    let raw = call.raw_output.as_deref().unwrap();
    let raw: serde_json::Value = serde_json::from_str(raw).unwrap();
    assert_eq!(raw["id"], "AAAA");
    let named = "[data: 60000 bytes]";
    assert_eq!(raw["result"], json!([named, named]));
    assert_eq!(raw["text"].as_str().unwrap().len(), 140_000);
}

#[test]
fn token_usage_and_the_cumulative_total_are_converted() {
    use agent_client_protocol::v2::schema::{CumulativeUsage, TokenUsage, Usage, UsageUpdate};

    let usage = Usage::new(1300)
        .input_tokens(1000u64)
        .output_tokens(300u64)
        .thought_tokens(200u64)
        .cached_read_tokens(600u64);
    let expected = TokenUsageBreakdown {
        total_tokens: 1300,
        input_tokens: Some(1000),
        output_tokens: Some(300),
        thought_tokens: Some(200),
        cached_read_tokens: Some(600),
        cached_write_tokens: None,
    };
    let mut events = Vec::new();
    let mut emit = |event| events.push(event);
    for update in [
        SessionUpdate::TokenUsage(TokenUsage::new(usage.clone())),
        SessionUpdate::UsageUpdate(
            UsageUpdate::new().cumulative_usage(CumulativeUsage::new(usage)),
        ),
        SessionUpdate::UsageUpdate(UsageUpdate::new()),
    ] {
        handle_session_update("s1", update, &mut emit);
    }

    assert!(matches!(&events[0], AgentEvent::TokenUsage(u) if *u == expected));
    assert!(matches!(
        &events[1],
        AgentEvent::UsageUpdated { cumulative: FieldPatch::Set(u), .. } if *u == expected
    ));
    assert!(matches!(
        &events[2],
        AgentEvent::UsageUpdated {
            cumulative: FieldPatch::Unchanged,
            ..
        }
    ));
}

#[test]
fn test_convert_auth_methods_agent_and_terminal() {
    let methods = vec![
        AuthMethod::Agent(AuthMethodAgent::new("oauth", "Sign in with Browser")),
        AuthMethod::Terminal(
            AuthMethodTerminal::new("cli-login", "Claude CLI Login")
                .args(vec!["--cli".into(), "/login".into()]),
        ),
    ];

    let ui = convert_auth_methods("claude-agent-acp", &[], methods);
    assert_eq!(ui.len(), 2);
    assert_eq!(ui[0].kind, AuthMethodKindUi::Agent);
    match &ui[1].kind {
        AuthMethodKindUi::Terminal {
            display_command,
            args,
            ..
        } => {
            assert_eq!(display_command, "claude-agent-acp --cli /login");
            assert_eq!(args, &["--cli", "/login"]);
        }
        _ => panic!("expected terminal auth method"),
    }
}

#[test]
fn test_convert_elicitation_form_and_url() {
    use agent_client_protocol::v2::schema::{
        BooleanPropertySchema, ElicitationFormMode, ElicitationId, ElicitationSchema,
        ElicitationScope, ElicitationSessionScope, ElicitationUrlMode, SessionId,
        StringPropertySchema,
    };

    let mut props = ElicitationSchema::new().title("Deploy Settings");
    props.required = Some(vec!["env".to_string()]);
    props.properties.insert(
        "env".to_string(),
        ElicitationPropertySchema::String(
            StringPropertySchema::new()
                .title("Environment")
                .enum_values(vec!["staging".into(), "prod".into()])
                .default_value("staging"),
        ),
    );
    props.properties.insert(
        "dry_run".to_string(),
        ElicitationPropertySchema::Boolean(
            BooleanPropertySchema::new()
                .title("Dry run")
                .default_value(true),
        ),
    );

    let form_req = CreateElicitationRequest::new(
        ElicitationMode::Form(ElicitationFormMode::new(
            ElicitationScope::Session(ElicitationSessionScope::new(SessionId::new("s1"))),
            props,
        )),
        "Choose deployment options",
    );

    let pending = convert_elicitation_request(7, &form_req).expect("form elicitation");
    assert_eq!(pending.request_id, 7);
    let ElicitationModeUi::Form { schema } = pending.mode else {
        panic!("expected form mode");
    };
    assert_eq!(schema["title"], "Deploy Settings");
    assert_eq!(schema["required"], serde_json::json!(["env"]));
    let properties = schema["properties"].as_object().unwrap();
    assert!(properties.keys().map(String::as_str).eq(["env", "dry_run"]));
    assert_eq!(
        properties["env"]["enum"],
        serde_json::json!(["staging", "prod"])
    );
    assert_eq!(properties["dry_run"]["default"], true);

    let url_req = CreateElicitationRequest::new(
        ElicitationMode::Url(ElicitationUrlMode::new(
            ElicitationScope::Session(ElicitationSessionScope::new(SessionId::new("s1"))),
            ElicitationId::new("e1"),
            "https://example.com/auth",
        )),
        "Complete browser verification",
    );
    let pending_url = convert_elicitation_request(8, &url_req).expect("url elicitation");
    assert!(matches!(
        pending_url.mode,
        ElicitationModeUi::Url { ref url, .. } if url == "https://example.com/auth"
    ));

    use agent_client_protocol::v2::schema::ElicitationContentValue as Content;
    for is_form in [true, false] {
        let response = elicitation_decision_to_response(
            ElicitationDecision::Accept(Default::default()),
            is_form,
        );
        let ElicitationAction::Accept(accepted) = response.action else {
            panic!("expected acceptance");
        };
        assert_eq!(accepted.content.is_some(), is_form);
    }

    let values = serde_json::json!({
        "env": "prod", "dry_run": false, "replicas": 3, "ratio": 0.5, "tags": ["a", "b"]
    });
    let resp = elicitation_decision_to_response(
        ElicitationDecision::Accept(values.as_object().unwrap().clone()),
        true,
    );
    let ElicitationAction::Accept(accepted) = resp.action else {
        panic!("expected acceptance");
    };
    let content = accepted.content.unwrap();
    assert_eq!(content["env"], Content::String("prod".into()));
    assert_eq!(content["dry_run"], Content::Boolean(false));
    assert_eq!(content["replicas"], Content::Integer(3));
    assert_eq!(content["ratio"], Content::Number(0.5));
    assert_eq!(
        content["tags"],
        Content::StringArray(vec!["a".into(), "b".into()])
    );
}

#[test]
fn test_end_to_end_v2_sessions_list_prompt_resume_delete() {
    use crate::thread::{AcpThread, SessionListState, ThreadEntry};
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, AgentMessage, CancelToolCallResponse, CloseSessionRequest,
        CloseSessionResponse, Command, CompactionId, CompactionSummaryChunk, CompactionUpdate,
        Cost, DeleteSessionResponse, ElicitationId, IdleStateUpdate, InitializeResponse,
        ListSessionsResponse, MessageId, NewSessionRequest, NewSessionResponse, PlanEntry, PlanId,
        PlanUpdate, PromptCapabilities, PromptRequest, PromptResponse, ReplayComplete,
        ResumeSessionResponse, RunningStateUpdate, SessionCapabilities, SessionConfigBoolean,
        SessionConfigId, SessionDeleteCapabilities, SessionId, SessionInfoUpdate,
        SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason,
        TextCommandInput, UsageUpdate, UserMessage,
    };

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let cwd = std::env::current_dir().unwrap();
        let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

        let sessions_store: Arc<Mutex<Vec<SessionInfo>>> = Arc::new(Mutex::new(vec![
            SessionInfo::new(SessionId::new("s-hist"), AbsolutePath::new(&abs_cwd))
                .title("Earlier Architecture Chat")
                .updated_at("2026-11-27T10:00:00Z"),
        ]));
        let next_sid = Arc::new(AtomicU64::new(1));

        let store_new = sessions_store.clone();
        let sid_counter = next_sid.clone();
        let store_list = sessions_store.clone();
        let store_delete = sessions_store.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-acp-v2-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new().session(
                            SessionCapabilities::new()
                                .delete(SessionDeleteCapabilities::new())
                                .prompt(PromptCapabilities::new()),
                        );
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-agent", "1.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        let id = format!("s-{}", sid_counter.fetch_add(1, Ordering::Relaxed));
                        store_new
                            .lock()
                            .unwrap()
                            .insert(0, SessionInfo::new(SessionId::new(id.clone()), req.cwd));
                        let cmd = AvailableCommand::Command(
                            Command::new("review", "Review active diff").input(
                                AvailableCommandInput::Text(TextCommandInput::new("target")),
                            ),
                        );
                        let bool_cfg = SessionConfigOption::new(
                            SessionConfigId::new("thinking"),
                            "Extended Thinking",
                            SessionConfigKind::Boolean(SessionConfigBoolean::new(false)),
                        );
                        responder.respond(
                            NewSessionResponse::new(SessionId::new(id))
                                .config_options(vec![bool_cfg])
                                .available_commands(vec![cmd]),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: SetSessionConfigOptionRequest,
                                responder: Responder<SetSessionConfigOptionResponse>,
                                _cx: ConnectionTo<Client>| {
                        let enabled =
                            matches!(req.value, SessionConfigOptionValue::Boolean { value: true });
                        let updated = SessionConfigOption::new(
                            req.config_id,
                            "Extended Thinking",
                            SessionConfigKind::Boolean(SessionConfigBoolean::new(enabled)),
                        );
                        responder.respond(SetSessionConfigOptionResponse::new(vec![updated]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CancelToolCallRequest,
                                responder: Responder<CancelToolCallResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CancelToolCallResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        let list = store_list.lock().unwrap().clone();
                        responder.respond(ListSessionsResponse::new(list))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        let sid = req.session_id.clone();
                        let msg_id = MessageId::new("u-live-1");
                        responder.respond(PromptResponse::new(msg_id.clone()))?;

                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::UserMessage(
                                UserMessage::new(msg_id).content(req.prompt),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::StateUpdate(StateUpdate::Running(
                                RunningStateUpdate::new(),
                            )),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new("Hello from mock v2!")),
                                MessageId::new("a-live-1"),
                            )),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::UsageUpdate(
                                UsageUpdate::new()
                                    .used(4096)
                                    .size(128_000)
                                    .cost(Cost::new(0.0125, "USD")),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::items(
                                PlanId::new("plan-1"),
                                vec![PlanEntry::new(
                                    "Verify ACP v2",
                                    PlanEntryPriority::High,
                                    PlanEntryStatus::Completed,
                                )],
                            ))),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::CompactionUpdate(
                                CompactionUpdate::new(CompactionId::new("cmp-1"))
                                    .status(CompactionStatus::Completed),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::CompactionSummaryChunk(CompactionSummaryChunk::new(
                                CompactionId::new("cmp-1"),
                                ContentBlock::Text(TextContent::new("Compacted 3 turns.")),
                            )),
                        ));
                        let _ = cx.send_notification(CompleteElicitationNotification::new(
                            ElicitationId::new("e-url-1"),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::SessionInfoUpdate(
                                SessionInfoUpdate::new().title("Live Greeting"),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::StateUpdate(StateUpdate::Idle(
                                IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                            )),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ResumeSessionRequest,
                                responder: Responder<ResumeSessionResponse>,
                                cx: ConnectionTo<Client>| {
                        assert!(
                            matches!(req.replay_from, Some(ReplayFrom::Start(_))),
                            "client must request ReplayFrom::Start on session/resume"
                        );
                        let sid = req.session_id.clone();
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::UserMessage(
                                UserMessage::new(MessageId::new("u-hist-1")).content(vec![
                                    ContentBlock::Text(TextContent::new("Previous user prompt")),
                                ]),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::AgentMessage(
                                AgentMessage::new(MessageId::new("a-hist-1")).content(vec![
                                    ContentBlock::Text(TextContent::new("Previous agent answer")),
                                ]),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::ReplayComplete(ReplayComplete::new()),
                        ));
                        responder.respond(ResumeSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: DeleteSessionRequest,
                                responder: Responder<DeleteSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        store_delete
                            .lock()
                            .unwrap()
                            .retain(|s| s.session_id != req.session_id);
                        responder.respond(DeleteSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

        let client_cwd = abs_cwd.clone();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-agent",
                Vec::new(),
                client_cwd,
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        let mut thread = AcpThread::new();
        let mut session_list = SessionListState::default();

        // 1. Wait for Connected + auto SessionsListed
        let mut saw_connected = false;
        let mut saw_listed = false;
        while !(saw_connected && saw_listed) {
            let ev = ev_rx.recv().await.expect("event channel open");
            match &ev {
                AgentEvent::Connected { capabilities, .. } => {
                    assert!(capabilities.can_delete_session);
                    saw_connected = true;
                }
                AgentEvent::SessionsListed {
                    sessions,
                    next_cursor,
                    append,
                } => {
                    session_list.apply_listed(sessions.clone(), next_cursor.clone(), *append);
                    saw_listed = true;
                }
                _ => {}
            }
            thread.apply_event(&ev);
        }
        assert_eq!(thread.session_id(), Some("s-1"));
        assert_eq!(thread.available_commands().len(), 1);
        assert_eq!(thread.available_commands()[0].name, "review");
        assert!(session_list.find("s-hist").is_some());

        // 2. Toggle boolean config option + cancel a tool call
        req_tx
            .send(AgentRequest::SetConfigOption {
                session_id: None,
                config_id: "thinking".into(),
                value: ConfigOptionValueUi::Boolean(true),
            })
            .await
            .unwrap();
        let ev = ev_rx.recv().await.expect("config update event");
        thread.apply_event(&ev);
        assert!(matches!(
            thread.config_options()[0].kind,
            ConfigOptionKindUi::Boolean {
                current_value: true
            }
        ));

        req_tx
            .send(AgentRequest::CancelToolCall {
                session_id: None,
                tool_call_id: "tc-live".into(),
            })
            .await
            .unwrap();

        // 3. Send prompt -> verify reconciled user message, assistant text, usage, plan, compaction, title
        thread.push_user_message("Ping", vec![]);
        req_tx
            .send(AgentRequest::Prompt {
                session_id: None,
                content: "Ping".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let mut saw_elicit_complete = false;
        loop {
            let ev = ev_rx.recv().await.expect("event channel open");
            if let AgentEvent::SessionInfoUpdated {
                session_id,
                title,
                updated_at,
            } = &ev
            {
                session_list.apply_info_update(session_id, title, updated_at);
            }
            if matches!(
                unwrap_session_event(&ev),
                AgentEvent::ElicitationCompleted { elicitation_id } if elicitation_id == "e-url-1"
            ) {
                saw_elicit_complete = true;
            }
            let done = matches!(
                unwrap_session_event(&ev),
                AgentEvent::SessionState(SessionActivity::Idle { .. })
            );
            thread.apply_event(&ev);
            if done {
                break;
            }
        }
        assert!(saw_elicit_complete);
        assert_eq!(thread.entries().len(), 3);
        assert!(matches!(thread.entries()[0], ThreadEntry::User(_)));
        assert!(matches!(thread.entries()[1], ThreadEntry::Assistant(_)));
        assert!(matches!(thread.entries()[2], ThreadEntry::Compaction(_)));
        assert_eq!(thread.title(), Some("Live Greeting"));
        assert_eq!(thread.usage().unwrap().used, 4096);
        assert_eq!(thread.plans().len(), 1);

        // 4. Resume `s-hist` -> verify full replay + ReplayComplete
        req_tx
            .send(AgentRequest::ResumeSession {
                session_id: "s-hist".into(),
                cwd: abs_cwd.clone(),
                title: Some("Earlier Architecture Chat".into()),
                cursor: None,
                setup: SessionSetupOptions::default(),
            })
            .await
            .unwrap();

        loop {
            let ev = ev_rx.recv().await.expect("event channel open");
            let done = matches!(ev, AgentEvent::SessionResumed { .. });
            thread.apply_event(&ev);
            if done {
                break;
            }
        }
        assert_eq!(thread.session_id(), Some("s-hist"));
        assert!(!thread.is_replaying());
        assert_eq!(thread.entries().len(), 2);
        let ThreadEntry::User(replayed_user) = &thread.entries()[0] else {
            panic!("expected replayed user entry");
        };
        assert_eq!(replayed_user.content, "Previous user prompt");

        // 4. Delete `s-1` -> verify SessionDeleted + refreshed list
        req_tx
            .send(AgentRequest::DeleteSession {
                session_id: "s-1".into(),
            })
            .await
            .unwrap();
        let mut saw_deleted = false;
        let mut saw_refreshed = false;
        while !(saw_deleted && saw_refreshed) {
            let ev = ev_rx.recv().await.expect("event channel open");
            match &ev {
                AgentEvent::SessionDeleted { session_id } if session_id == "s-1" => {
                    session_list.remove(session_id);
                    saw_deleted = true;
                }
                AgentEvent::SessionsListed {
                    sessions,
                    next_cursor,
                    append,
                } if saw_deleted => {
                    session_list.apply_listed(sessions.clone(), next_cursor.clone(), *append);
                    saw_refreshed = true;
                }
                _ => {}
            }
            thread.apply_event(&ev);
        }
        assert!(session_list.find("s-1").is_none());
        assert!(session_list.find("s-hist").is_some());

        // 5. Disconnect cleanly
        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let exit = client_task.await.expect("client loop exited cleanly");
        assert!(matches!(exit, ConnectionExit::Disconnected));
        drop(agent_task);
    });
}

#[test]
fn test_cancel_request_dismisses_pending_permission_and_passes_setup_options() {
    use crate::thread::AcpThread;
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, InitializeResponse,
        ListSessionsResponse, NewSessionResponse, PermissionOption, PermissionOptionId,
        PromptCapabilities, PromptRequest, PromptResponse,
        SessionAdditionalDirectoriesCapabilities, SessionCapabilities, SessionId,
        SessionSystemPromptCapabilities,
    };

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let cwd = std::env::current_dir().unwrap();
        let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        let saw_setup = Arc::new(Mutex::new(false));
        let saw_setup_agent = saw_setup.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-cancel-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new().session(
                            SessionCapabilities::new()
                                .additional_directories(
                                    SessionAdditionalDirectoriesCapabilities::new(),
                                )
                                .system_prompt(SessionSystemPromptCapabilities::new())
                                .prompt(PromptCapabilities::new()),
                        );
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-cancel-agent", "1.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        if !req.additional_directories.is_empty()
                            && req
                                .system_prompt
                                .as_ref()
                                .is_some_and(|sp| sp.mode == agent_client_protocol::v2::schema::SystemPromptMode::Append)
                        {
                            *saw_setup_agent.lock().unwrap() = true;
                        }
                        responder.respond(NewSessionResponse::new(SessionId::new("s-cancel")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        responder.respond(PromptResponse::new("u-1"))?;
                        let perm_req = RequestPermissionRequest::new(
                            req.session_id,
                            "Run command",
                            vec![PermissionOption::new(
                                PermissionOptionId::new("allow"),
                                "Allow",
                                PermissionOptionKind::AllowOnce,
                            )],
                        );
                        let sent = cx.send_request(perm_req);
                        // Cancel the in-flight permission request via `$/cancel_request`
                        let _ = sent.cancel();
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

        let setup = SessionSetupOptions {
            meta: None,
            additional_directories: vec![abs_cwd.clone()],
            system_prompt: Some("Be concise.".to_string()),
            system_prompt_mode: crate::services::agent::SystemPromptModeUi::Override,
            initial_config_options: Vec::new(),
            defer_initial_session: false,
            mcp_servers: Vec::new(),
            workspace_mcp: None,
            local_tools: false,
            local_tools_trust_agent: false,
            secret_refs: Vec::new(),
            hooks: None,
            hub: None,
            joins_only: false,
        };
        let client_cwd = abs_cwd.clone();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-cancel-agent",
                Vec::new(),
                client_cwd,
                setup,
                &req_rx,
                &ev_tx,
            )
            .await
        });

        let mut thread = AcpThread::new();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let connected = matches!(ev, AgentEvent::Connected { .. });
            thread.apply_event(&ev);
            if connected {
                break;
            }
        }
        assert!(
            *saw_setup.lock().unwrap(),
            "setup options should reach agent"
        );
        assert!(thread.capabilities().can_additional_directories);
        assert!(thread.capabilities().can_system_prompt);
        assert!(!thread.capabilities().can_system_prompt_override);

        req_tx
            .send(AgentRequest::Prompt {
                session_id: None,
                content: "trigger perm".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let mut saw_perm_requested = false;
        let mut saw_perm_cancelled = false;
        while !saw_perm_cancelled {
            let ev = ev_rx.recv().await.unwrap();
            match unwrap_session_event(&ev) {
                AgentEvent::PermissionRequested(_) => saw_perm_requested = true,
                AgentEvent::PermissionCancelled { .. } => saw_perm_cancelled = true,
                _ => {}
            }
            thread.apply_event(&ev);
        }
        assert!(saw_perm_requested);
        assert!(thread.pending_permissions().is_empty());

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_convert_mcp_servers_and_unstable_updates() {
    use std::collections::BTreeMap;

    use agent_client_protocol::v2::schema::{
        CursorUpdate, PromptSuggestion, PromptSuggestionsUpdate,
    };

    let mut env = BTreeMap::new();
    env.insert("API_KEY".to_string(), "secret".to_string());
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_string(), "Bearer tok".to_string());

    let configs = vec![
        McpServerConfig::Stdio {
            name: "fs".into(),
            command: PathBuf::from("/usr/bin/mcp-fs"),
            args: vec!["--root".into(), "/workspace".into()],
            env,
        },
        // Duplicate name must be skipped to prevent -32602.
        McpServerConfig::Stdio {
            name: "fs".into(),
            command: PathBuf::from("/usr/bin/other"),
            args: vec![],
            env: BTreeMap::new(),
        },
        McpServerConfig::Http {
            name: "docs".into(),
            url: "https://mcp.example.com".into(),
            headers,
        },
        McpServerConfig::Acp {
            name: "local-acp".into(),
            command: PathBuf::from("/usr/bin/mcp-local"),
            args: vec!["--stdio".into()],
            env: BTreeMap::new(),
        },
    ];

    let bridge = McpAcpBridge::new();

    // Capability-gated: no transport advertised -> empty.
    assert!(convert_mcp_servers(&configs, &SessionCapabilitiesInfo::default(), &bridge).is_empty());

    // Only stdio advertised -> 1 server.
    let stdio_only = SessionCapabilitiesInfo {
        can_mcp_stdio: true,
        ..SessionCapabilitiesInfo::default()
    };
    let converted_stdio = convert_mcp_servers(&configs, &stdio_only, &bridge);
    assert_eq!(converted_stdio.len(), 1);
    assert!(matches!(converted_stdio[0], McpServer::Stdio(_)));

    // Stdio + HTTP + ACP advertised -> 3 deduplicated servers.
    let all = SessionCapabilitiesInfo {
        can_mcp_stdio: true,
        can_mcp_http: true,
        can_mcp_acp: true,
        ..SessionCapabilitiesInfo::default()
    };
    let converted = convert_mcp_servers(&configs, &all, &bridge);
    assert_eq!(converted.len(), 3);
    assert!(matches!(converted[0], McpServer::Stdio(_)));
    assert!(matches!(converted[1], McpServer::Http(_)));
    assert!(matches!(converted[2], McpServer::Acp(_)));

    // PromptSuggestionsUpdate & CursorUpdate mapping.
    let mut events = Vec::new();
    let mut emit = |ev| events.push(ev);
    let link_block = ContentBlock::ResourceLink(
        agent_client_protocol::v2::schema::ResourceLink::new("mod.rs", "file:///repo/src/mod.rs")
            .title("src/mod.rs")
            .description("Module entry point")
            .mime_type("text/x-rust")
            .size(1024),
    );
    handle_session_update(
        "s-1",
        SessionUpdate::PromptSuggestionsUpdate(PromptSuggestionsUpdate::new(vec![
            PromptSuggestion::new(vec![ContentBlock::Text(TextContent::new("Run cargo test"))]),
            PromptSuggestion::new(vec![ContentBlock::Text(TextContent::new("   "))]),
            PromptSuggestion::new(vec![
                ContentBlock::Text(TextContent::new("Review ")),
                link_block.clone(),
            ]),
            PromptSuggestion::new(vec![link_block]),
        ])),
        &mut emit,
    );
    handle_session_update(
        "s-1",
        SessionUpdate::CursorUpdate(
            CursorUpdate::new("cur-42")
                .anchor(
                    agent_client_protocol::v2::schema::CursorAnchor::UserMessage(
                        agent_client_protocol::v2::schema::CursorMessageAnchor::new(
                            "u-1",
                            agent_client_protocol::v2::schema::CursorAnchorPosition::Before,
                        ),
                    ),
                )
                .capabilities(
                    agent_client_protocol::v2::schema::CursorCapabilities::new()
                        .fork(agent_client_protocol::v2::schema::CursorForkCapabilities::new())
                        .rewind(agent_client_protocol::v2::schema::CursorRewindCapabilities::new()),
                ),
        ),
        &mut emit,
    );
    handle_session_update(
        "s-1",
        SessionUpdate::SessionRewound(agent_client_protocol::v2::schema::SessionRewound::new(
            "cur-42",
        )),
        &mut emit,
    );

    let mut iter = events.into_iter();
    match iter.next().unwrap() {
        AgentEvent::PromptSuggestionsUpdated(items) => {
            assert_eq!(items.len(), 3);
            assert_eq!(items[0].label, "Run cargo test");
            assert!(items[0].resource_labels.is_empty());
            assert_eq!(items[0].raw_blocks.len(), 1);

            assert_eq!(items[1].label, "Review");
            assert_eq!(items[1].resource_labels, vec!["src/mod.rs"]);
            assert_eq!(
                items[1].resource_files,
                vec![PathBuf::from("/repo/src/mod.rs")]
            );
            assert_eq!(items[1].display_summary(), "Review (src/mod.rs)");
            assert_eq!(items[1].raw_blocks.len(), 2);

            assert!(items[2].label.is_empty());
            assert_eq!(items[2].resource_labels, vec!["src/mod.rs"]);
            assert_eq!(items[2].display_summary(), "src/mod.rs");
            assert_eq!(items[2].raw_blocks.len(), 1);
        }
        other => panic!("expected PromptSuggestionsUpdated, got {other:?}"),
    }
    assert!(matches!(
        iter.next().unwrap(),
        AgentEvent::CursorUpdated {
            ref session_id,
            cursor: Some(ref cur),
            anchor: Some(crate::services::agent::CursorAnchorUi::UserMessage {
                ref message_id,
                position: crate::services::agent::CursorPositionUi::Before,
            }),
            capabilities: FieldPatch::Set(crate::services::agent::CursorCapabilitiesUi {
                can_fork: true,
                can_rewind: true,
            }),
        } if session_id == "s-1" && cur == "cur-42" && message_id == "u-1"
    ));
    assert!(matches!(
        iter.next().unwrap(),
        AgentEvent::SessionRewound {
            ref session_id,
            ref cursor_id,
        } if session_id == "s-1" && cursor_id == "cur-42"
    ));

    // StateUpdate.background conversion (reported items, empty list, and omitted).
    let mut bg_events = Vec::new();
    let mut emit_bg = |ev| bg_events.push(ev);
    let custom_bg: agent_client_protocol::v2::schema::BackgroundWork =
        serde_json::from_value(serde_json::json!({ "type": "_custom_watcher" })).unwrap();
    handle_session_update(
        "s-1",
        SessionUpdate::StateUpdate(StateUpdate::Idle(
            agent_client_protocol::v2::schema::IdleStateUpdate::new().background(vec![
                agent_client_protocol::v2::schema::BackgroundWork::Terminal(
                    agent_client_protocol::v2::schema::BackgroundTerminal::new("term-9"),
                ),
                agent_client_protocol::v2::schema::BackgroundWork::ToolCall(
                    agent_client_protocol::v2::schema::BackgroundToolCall::new("tc-9"),
                ),
                agent_client_protocol::v2::schema::BackgroundWork::Subagent(
                    agent_client_protocol::v2::schema::BackgroundSubagent::new("sub-9"),
                ),
                custom_bg,
            ]),
        )),
        &mut emit_bg,
    );
    handle_session_update(
        "s-1",
        SessionUpdate::StateUpdate(StateUpdate::Running(
            agent_client_protocol::v2::schema::RunningStateUpdate::new().background(vec![]),
        )),
        &mut emit_bg,
    );
    handle_session_update(
        "s-1",
        SessionUpdate::StateUpdate(StateUpdate::RequiresAction(
            agent_client_protocol::v2::schema::RequiresActionStateUpdate::new(),
        )),
        &mut emit_bg,
    );
    assert_eq!(bg_events.len(), 5);
    assert!(matches!(
        &bg_events[1],
        AgentEvent::BackgroundWorkUpdated(items)
            if items == &vec![
                crate::services::agent::BackgroundWorkUi::Terminal {
                    terminal_id: "term-9".into(),
                },
                crate::services::agent::BackgroundWorkUi::ToolCall {
                    tool_call_id: "tc-9".into(),
                },
                crate::services::agent::BackgroundWorkUi::Subagent {
                    session_id: "sub-9".into(),
                },
                crate::services::agent::BackgroundWorkUi::Other {
                    kind: "_custom_watcher".into(),
                },
            ]
    ));
    assert!(matches!(
        &bg_events[3],
        AgentEvent::BackgroundWorkUpdated(items) if items.is_empty()
    ));
    assert!(matches!(
        &bg_events[4],
        AgentEvent::SessionState(SessionActivity::RequiresAction)
    ));
}

#[test]
fn test_system_prompt_mode_append_override_and_fallback() {
    use agent_client_protocol::v2::schema::SystemPromptMode;

    let cwd = std::env::current_dir().unwrap();
    let bridge = McpAcpBridge::new();
    let setup_override = SessionSetupOptions {
        system_prompt: Some("Custom system instructions".into()),
        system_prompt_mode: crate::services::agent::SystemPromptModeUi::Override,
        ..Default::default()
    };

    // When agent advertises override capability, all session lifecycle requests send Override.
    let caps_with_override = SessionCapabilitiesInfo {
        can_system_prompt: true,
        can_system_prompt_override: true,
        ..Default::default()
    };
    let new_req = build_new_session_request(&cwd, &setup_override, &caps_with_override, &bridge);
    assert_eq!(
        new_req.system_prompt.as_ref().map(|sp| &sp.mode),
        Some(&SystemPromptMode::Override)
    );
    let resume_req = build_resume_session_request(
        "s-1",
        &cwd,
        None,
        &setup_override,
        &caps_with_override,
        &bridge,
    );
    assert_eq!(
        resume_req.system_prompt.as_ref().map(|sp| &sp.mode),
        Some(&SystemPromptMode::Override)
    );
    let fork_req = build_fork_session_request(
        "s-1",
        &cwd,
        None,
        &setup_override,
        &caps_with_override,
        &bridge,
    );
    assert_eq!(
        fork_req.system_prompt.as_ref().map(|sp| &sp.mode),
        Some(&SystemPromptMode::Override)
    );

    // Without override capability, safely fall back to Append.
    let caps_append_only = SessionCapabilitiesInfo {
        can_system_prompt: true,
        can_system_prompt_override: false,
        ..Default::default()
    };
    let fallback_req = build_new_session_request(&cwd, &setup_override, &caps_append_only, &bridge);
    assert_eq!(
        fallback_req.system_prompt.as_ref().map(|sp| &sp.mode),
        Some(&SystemPromptMode::Append)
    );

    // ContentBlock::Audio in AgentMessageChunk and AgentMessage emits AgentAudioChunk.
    let mut audio_events = Vec::new();
    let mut emit_audio = |ev| audio_events.push(ev);
    handle_session_update(
        "s-1",
        SessionUpdate::AgentMessageChunk(agent_client_protocol::v2::schema::ContentChunk::new(
            ContentBlock::Audio(agent_client_protocol::v2::schema::AudioContent::new(
                "AAAA",
                "audio/wav",
            )),
            "a-aud-1",
        )),
        &mut emit_audio,
    );
    handle_session_update(
        "s-1",
        SessionUpdate::AgentMessage(
            agent_client_protocol::v2::schema::AgentMessage::new("a-aud-2").content(vec![
                ContentBlock::Text(TextContent::new("Listen:")),
                ContentBlock::Audio(agent_client_protocol::v2::schema::AudioContent::new(
                    "BBBB",
                    "audio/mpeg",
                )),
            ]),
        ),
        &mut emit_audio,
    );
    assert!(matches!(
        &audio_events[0],
        AgentEvent::AgentAudioChunk {
            message_id,
            mime_type,
            data_base64,
        } if message_id == "a-aud-1" && mime_type == "audio/wav" && data_base64 == "AAAA"
    ));
    assert!(matches!(
        &audio_events[1],
        AgentEvent::AgentMessagePatch {
            message_id,
            content: FieldPatch::Set(text),
        } if message_id == "a-aud-2" && text == "Listen:"
    ));
    assert!(matches!(
        &audio_events[2],
        AgentEvent::AgentAudioChunk {
            message_id,
            mime_type,
            data_base64,
        } if message_id == "a-aud-2" && mime_type == "audio/mpeg" && data_base64 == "BBBB"
    ));
}

#[test]
fn test_prompt_idempotency_key_and_safe_retry() {
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, IdleStateUpdate,
        InitializeResponse, ListSessionsResponse, NewSessionResponse, PromptCapabilities,
        PromptRequest, PromptResponse, SessionCapabilities, SessionId, StopReason,
    };

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let cwd = std::env::current_dir().unwrap();
        let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

        let seen_keys: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_keys_agent = seen_keys.clone();
        let attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempt_agent = attempt.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-idempotent-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new()
                            .session(SessionCapabilities::new().prompt(PromptCapabilities::new()));
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-idempotent-agent", "1.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-idem")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        seen_keys_agent
                            .lock()
                            .unwrap()
                            .push(req.idempotency_key.map(|k| k.to_string()));
                        let n = attempt_agent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 0 {
                            return responder.respond_with_error(
                                agent_client_protocol::Error::internal_error()
                                    .data("transient failure"),
                            );
                        }
                        let sid = req.session_id.clone();
                        responder.respond(PromptResponse::new("u-idem-1"))?;
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::StateUpdate(StateUpdate::Idle(
                                IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                            )),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let client_cwd = abs_cwd.clone();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-idempotent-agent",
                Vec::new(),
                client_cwd,
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        loop {
            if matches!(ev_rx.recv().await.unwrap(), AgentEvent::Connected { .. }) {
                break;
            }
        }

        // First prompt fails transiently and returns PromptRejected with its generated idempotency key.
        req_tx
            .send(AgentRequest::Prompt {
                session_id: Some("s-idem".into()),
                content: "Do work once".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let (retry_key, retry_blocks, retry_fallback) = loop {
            let ev = ev_rx.recv().await.unwrap();
            if let AgentEvent::PromptRejected {
                idempotency_key,
                raw_blocks,
                fallback_content,
                ..
            } = unwrap_session_event(&ev)
            {
                break (
                    idempotency_key.clone(),
                    raw_blocks.clone(),
                    fallback_content.clone(),
                );
            }
        };
        assert!(!retry_key.is_empty());

        // Retry with the exact same idempotency_key and blocks.
        req_tx
            .send(AgentRequest::PromptBlocks {
                session_id: Some("s-idem".into()),
                fallback_content: retry_fallback,
                raw_blocks: retry_blocks,
                idempotency_key: Some(retry_key.clone()),
            })
            .await
            .unwrap();

        let mut accepted = None;
        let mut saw_idle = false;
        while !(accepted.is_some() && saw_idle) {
            let ev = ev_rx.recv().await.unwrap();
            match unwrap_session_event(&ev) {
                AgentEvent::PromptAccepted { message_id } => accepted = Some(message_id.clone()),
                AgentEvent::SessionState(SessionActivity::Idle { .. }) => saw_idle = true,
                _ => {}
            }
        }
        assert_eq!(accepted.as_deref(), Some("u-idem-1"));

        {
            let keys = seen_keys.lock().unwrap();
            assert_eq!(keys.len(), 2);
            assert_eq!(keys[0].as_deref(), Some(retry_key.as_str()));
            assert_eq!(keys[1].as_deref(), Some(retry_key.as_str()));
        }

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_end_to_end_unstable_extensions_and_mcp_servers() {
    use std::collections::BTreeMap;

    use crate::thread::{AcpThread, SessionListState};
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, ArchiveSessionResponse, CloseSessionRequest, CloseSessionResponse,
        ContentChunk, CursorAnchor, CursorAnchorPosition, CursorCapabilities,
        CursorForkCapabilities, CursorMessageAnchor, CursorRewindCapabilities, CursorUpdate,
        ForkSessionResponse, IdleStateUpdate, InitializeResponse, ListSessionsResponse,
        McpCapabilities, McpHttpCapabilities, McpStdioCapabilities, NewSessionResponse,
        PromptCapabilities, PromptRequest, PromptResponse, PromptSuggestion,
        PromptSuggestionsUpdate, ResourceLink, RewindSessionRequest, RewindSessionResponse,
        SessionArchiveCapabilities, SessionCapabilities, SessionForkCapabilities, SessionId,
        SessionRewound, SessionTitleCapabilities, SetSessionTitleResponse, StopReason,
        UnarchiveSessionResponse,
    };

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let cwd = std::env::current_dir().unwrap();
        let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

        let saw_prompt_suggestions_cap = Arc::new(Mutex::new(false));
        let saw_rewind_cap = Arc::new(Mutex::new(false));
        let saw_rewound_cursor = Arc::new(Mutex::new(None::<String>));
        let saw_prompts: Arc<Mutex<Vec<Vec<ContentBlock>>>> = Arc::new(Mutex::new(Vec::new()));
        let saw_new_mcp = Arc::new(Mutex::new(0usize));
        let saw_fork_cursor = Arc::new(Mutex::new(None::<String>));
        let saw_fork_mcp = Arc::new(Mutex::new(0usize));
        let sessions_store: Arc<Mutex<Vec<SessionInfo>>> = Arc::new(Mutex::new(vec![
            SessionInfo::new(SessionId::new("s-old"), AbsolutePath::new(&abs_cwd))
                .title("Old Session")
                .archived(false),
        ]));

        let cap_flag = saw_prompt_suggestions_cap.clone();
        let rewind_cap_flag = saw_rewind_cap.clone();
        let rewound_cursor_slot = saw_rewound_cursor.clone();
        let prompts_log = saw_prompts.clone();
        let new_mcp_count = saw_new_mcp.clone();
        let fork_cursor_slot = saw_fork_cursor.clone();
        let fork_mcp_count = saw_fork_mcp.clone();
        let store_new = sessions_store.clone();
        let store_list = sessions_store.clone();
        let store_fork = sessions_store.clone();
        let store_title = sessions_store.clone();
        let store_archive = sessions_store.clone();
        let store_unarchive = sessions_store.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-unstable-agent")
                .on_receive_request(
                    async move |req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        if req
                            .capabilities
                            .session
                            .as_ref()
                            .and_then(|s| s.prompt_suggestions.as_ref())
                            .is_some()
                        {
                            *cap_flag.lock().unwrap() = true;
                        }
                        if req
                            .capabilities
                            .session
                            .as_ref()
                            .and_then(|s| s.rewind.as_ref())
                            .is_some()
                        {
                            *rewind_cap_flag.lock().unwrap() = true;
                        }
                        let caps = AgentCapabilities::new().session(
                            SessionCapabilities::new()
                                .fork(SessionForkCapabilities::new())
                                .archive(SessionArchiveCapabilities::new())
                                .title(SessionTitleCapabilities::new())
                                .mcp(
                                    McpCapabilities::new()
                                        .stdio(McpStdioCapabilities::new())
                                        .http(McpHttpCapabilities::new()),
                                )
                                .prompt(PromptCapabilities::new()),
                        );
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-unstable-agent", "1.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        *new_mcp_count.lock().unwrap() = req.mcp_servers.len();
                        store_new.lock().unwrap().insert(
                            0,
                            SessionInfo::new(SessionId::new("s-main"), req.cwd).archived(false),
                        );
                        responder.respond(NewSessionResponse::new(SessionId::new("s-main")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        let include_archived =
                            matches!(req.archived, Some(SessionArchiveFilter::Include));
                        let list: Vec<SessionInfo> = store_list
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|s| include_archived || !s.archived.unwrap_or(false))
                            .cloned()
                            .collect();
                        responder.respond(ListSessionsResponse::new(list))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        let sid = req.session_id.clone();
                        let turn_no = {
                            let mut log = prompts_log.lock().unwrap();
                            log.push(req.prompt);
                            log.len()
                        };
                        let user_mid = format!("u-{turn_no}");
                        let agent_mid = format!("a-{turn_no}");
                        let cursor_id = format!("cur-turn-{turn_no}");
                        responder.respond(PromptResponse::new(user_mid.clone()))?;
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::UserMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(format!("Prompt {turn_no}"))),
                                user_mid,
                            )),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(format!("Reply {turn_no}"))),
                                agent_mid.clone(),
                            )),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::CursorUpdate(
                                CursorUpdate::new(cursor_id)
                                    .anchor(CursorAnchor::AgentMessage(CursorMessageAnchor::new(
                                        agent_mid,
                                        CursorAnchorPosition::After,
                                    )))
                                    .capabilities(
                                        CursorCapabilities::new()
                                            .fork(CursorForkCapabilities::new())
                                            .rewind(CursorRewindCapabilities::new()),
                                    ),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::PromptSuggestionsUpdate(PromptSuggestionsUpdate::new(
                                vec![
                                    PromptSuggestion::new(vec![ContentBlock::Text(
                                        TextContent::new("Add docs"),
                                    )]),
                                    PromptSuggestion::new(vec![
                                        ContentBlock::Text(TextContent::new("Inspect ")),
                                        ContentBlock::ResourceLink(
                                            ResourceLink::new("lib.rs", "file:///repo/src/lib.rs")
                                                .title("src/lib.rs")
                                                .mime_type("text/x-rust")
                                                .size(512),
                                        ),
                                    ]),
                                ],
                            )),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::StateUpdate(StateUpdate::Idle(
                                IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                            )),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: SetSessionTitleRequest,
                                responder: Responder<SetSessionTitleResponse>,
                                _cx: ConnectionTo<Client>| {
                        let normalized = req.title.trim().to_string();
                        if let Some(info) = store_title
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .find(|s| s.session_id == req.session_id)
                        {
                            info.title = Some(normalized.clone());
                        }
                        responder.respond(SetSessionTitleResponse::new(normalized))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ForkSessionRequest,
                                responder: Responder<ForkSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        *fork_cursor_slot.lock().unwrap() = req.cursor_id.map(|c| c.to_string());
                        *fork_mcp_count.lock().unwrap() = req.mcp_servers.len();
                        store_fork.lock().unwrap().insert(
                            0,
                            SessionInfo::new(SessionId::new("s-fork-1"), req.cwd)
                                .title("Forked Session")
                                .archived(false),
                        );
                        responder.respond(ForkSessionResponse::new(SessionId::new("s-fork-1")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: RewindSessionRequest,
                                responder: Responder<RewindSessionResponse>,
                                cx: ConnectionTo<Client>| {
                        *rewound_cursor_slot.lock().unwrap() = Some(req.cursor_id.to_string());
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            req.session_id,
                            SessionUpdate::SessionRewound(SessionRewound::new(req.cursor_id)),
                        ));
                        responder.respond(RewindSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ArchiveSessionRequest,
                                responder: Responder<ArchiveSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        if let Some(info) = store_archive
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .find(|s| s.session_id == req.session_id)
                        {
                            info.archived = Some(true);
                        }
                        responder.respond(ArchiveSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: UnarchiveSessionRequest,
                                responder: Responder<UnarchiveSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        if let Some(info) = store_unarchive
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .find(|s| s.session_id == req.session_id)
                        {
                            info.archived = Some(false);
                        }
                        responder.respond(UnarchiveSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

        let setup = SessionSetupOptions {
            meta: None,
            additional_directories: vec![],
            system_prompt: None,
            system_prompt_mode: crate::services::agent::SystemPromptModeUi::Append,
            initial_config_options: Vec::new(),
            defer_initial_session: false,
            mcp_servers: vec![
                McpServerConfig::Stdio {
                    name: "git".into(),
                    command: PathBuf::from("/usr/bin/mcp-git"),
                    args: vec![],
                    env: BTreeMap::new(),
                },
                McpServerConfig::Http {
                    name: "search".into(),
                    url: "https://search.example.com/mcp".into(),
                    headers: BTreeMap::new(),
                },
            ],
            workspace_mcp: None,
            local_tools: false,
            local_tools_trust_agent: false,
            secret_refs: Vec::new(),
            hooks: None,
            hub: None,
            joins_only: false,
        };

        let client_cwd = abs_cwd.clone();
        let initial_setup = setup.clone();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-unstable-agent",
                Vec::new(),
                client_cwd,
                initial_setup,
                &req_rx,
                &ev_tx,
            )
            .await
        });

        let mut thread = AcpThread::new();
        let mut session_list = SessionListState::default();

        // 1. Connect + initial list
        let mut saw_connected = false;
        let mut saw_listed = false;
        while !(saw_connected && saw_listed) {
            let ev = ev_rx.recv().await.unwrap();
            match &ev {
                AgentEvent::Connected { capabilities, .. } => {
                    assert!(capabilities.can_fork_session);
                    assert!(capabilities.can_set_title);
                    assert!(capabilities.can_archive_session);
                    assert!(capabilities.can_mcp_stdio);
                    assert!(capabilities.can_mcp_http);
                    saw_connected = true;
                }
                AgentEvent::SessionsListed {
                    sessions,
                    next_cursor,
                    append,
                } => {
                    session_list.apply_listed(sessions.clone(), next_cursor.clone(), *append);
                    saw_listed = true;
                }
                _ => {}
            }
            thread.apply_event(&ev);
        }
        assert!(*saw_prompt_suggestions_cap.lock().unwrap());
        assert!(*saw_rewind_cap.lock().unwrap());
        assert_eq!(*saw_new_mcp.lock().unwrap(), 2);

        // 2. Prompt -> receive CursorUpdate + PromptSuggestionsUpdate
        req_tx
            .send(AgentRequest::Prompt {
                session_id: None,
                content: "Hello".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let done = matches!(
                unwrap_session_event(&ev),
                AgentEvent::SessionState(SessionActivity::Idle { .. })
            );
            thread.apply_event(&ev);
            if done {
                break;
            }
        }
        assert_eq!(thread.replay_cursor(), Some("cur-turn-1"));
        assert_eq!(thread.prompt_suggestions().len(), 2);
        assert_eq!(thread.prompt_suggestions()[0].label, "Add docs");
        assert_eq!(thread.prompt_suggestions()[1].label, "Inspect");
        assert_eq!(
            thread.prompt_suggestions()[1].resource_labels,
            vec!["src/lib.rs"]
        );

        // 2b. Submit the resource-linked suggestion verbatim via PromptBlocks and
        // verify the agent receives the exact Text + ResourceLink ContentBlocks unchanged.
        let sug_with_link = thread.prompt_suggestions()[1].clone();
        req_tx
            .send(AgentRequest::PromptBlocks {
                session_id: None,
                fallback_content: sug_with_link.display_summary(),
                raw_blocks: sug_with_link.raw_blocks,
                idempotency_key: None,
            })
            .await
            .unwrap();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let done = matches!(
                unwrap_session_event(&ev),
                AgentEvent::SessionState(SessionActivity::Idle { .. })
            );
            thread.apply_event(&ev);
            if done {
                break;
            }
        }
        {
            let prompts = saw_prompts.lock().unwrap();
            assert_eq!(prompts.len(), 2);
            let roundtripped = &prompts[1];
            assert_eq!(roundtripped.len(), 2);
            assert!(matches!(
                &roundtripped[0],
                ContentBlock::Text(t) if t.text == "Inspect "
            ));
            assert!(matches!(
                &roundtripped[1],
                ContentBlock::ResourceLink(link)
                    if link.name == "lib.rs"
                        && link.uri == "file:///repo/src/lib.rs"
                        && link.title.as_deref() == Some("src/lib.rs")
                        && link.mime_type.as_ref().map(AsRef::as_ref) == Some("text/x-rust")
                        && link.size == Some(512)
            ));
        }

        // 2c. RewindSession back to cur-turn-1 -> emits SessionRewound and truncates turn 2
        assert_eq!(thread.entries().len(), 4);
        req_tx
            .send(AgentRequest::RewindSession {
                session_id: "s-main".into(),
                cursor_id: "cur-turn-1".into(),
            })
            .await
            .unwrap();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let is_rewound = matches!(unwrap_session_event(&ev), AgentEvent::SessionRewound { .. });
            thread.apply_event(&ev);
            if is_rewound {
                break;
            }
        }
        assert_eq!(
            saw_rewound_cursor.lock().unwrap().as_deref(),
            Some("cur-turn-1")
        );
        assert_eq!(thread.entries().len(), 2);
        assert_eq!(thread.replay_cursor(), Some("cur-turn-1"));

        // 3. SetSessionTitle -> updates both thread and session list with normalized title
        req_tx
            .send(AgentRequest::SetSessionTitle {
                session_id: "s-main".into(),
                title: "  Renamed Main  ".into(),
            })
            .await
            .unwrap();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let is_info = matches!(&ev, AgentEvent::SessionInfoUpdated { .. });
            if let AgentEvent::SessionInfoUpdated {
                session_id,
                title,
                updated_at,
            } = &ev
            {
                session_list.apply_info_update(session_id, title, updated_at);
            }
            thread.apply_event(&ev);
            if is_info {
                break;
            }
        }
        assert_eq!(thread.title(), Some("Renamed Main"));
        assert_eq!(
            session_list.find("s-main").unwrap().title.as_deref(),
            Some("Renamed Main")
        );

        // 4. ForkSession at cursor -> emits SessionCreated + refreshes list
        req_tx
            .send(AgentRequest::ForkSession {
                session_id: "s-main".into(),
                cwd: None,
                cursor_id: Some("cur-turn-1".into()),
                setup: setup.clone(),
            })
            .await
            .unwrap();
        let mut saw_forked = false;
        let mut saw_fork_list = false;
        while !(saw_forked && saw_fork_list) {
            let ev = ev_rx.recv().await.unwrap();
            match &ev {
                AgentEvent::SessionCreated { session_id, .. } if session_id == "s-fork-1" => {
                    saw_forked = true;
                }
                AgentEvent::SessionsListed {
                    sessions,
                    next_cursor,
                    append,
                } if saw_forked => {
                    session_list.apply_listed(sessions.clone(), next_cursor.clone(), *append);
                    saw_fork_list = true;
                }
                _ => {}
            }
            thread.apply_event(&ev);
        }
        assert_eq!(thread.session_id(), Some("s-fork-1"));
        assert_eq!(
            saw_fork_cursor.lock().unwrap().as_deref(),
            Some("cur-turn-1")
        );
        assert_eq!(*saw_fork_mcp.lock().unwrap(), 2);

        // 5. Archive `s-old`, verify hidden by default, then list with `show_archived: true`, then unarchive
        req_tx
            .send(AgentRequest::ArchiveSession {
                session_id: "s-old".into(),
            })
            .await
            .unwrap();
        let mut saw_archived = false;
        let mut saw_archive_list = false;
        while !(saw_archived && saw_archive_list) {
            let ev = ev_rx.recv().await.unwrap();
            match &ev {
                AgentEvent::SessionArchived {
                    session_id,
                    archived,
                } if session_id == "s-old" && *archived => {
                    session_list.set_archived(session_id, *archived);
                    saw_archived = true;
                }
                AgentEvent::SessionsListed {
                    sessions,
                    next_cursor,
                    append,
                } if saw_archived => {
                    session_list.apply_listed(sessions.clone(), next_cursor.clone(), *append);
                    saw_archive_list = true;
                }
                _ => {}
            }
            thread.apply_event(&ev);
        }
        assert!(session_list.find("s-old").is_none());

        session_list.set_show_archived(true);
        req_tx
            .send(AgentRequest::ListSessions {
                filter_cwd: true,
                cursor: None,
                show_archived: true,
            })
            .await
            .unwrap();
        let ev = ev_rx.recv().await.unwrap();
        if let AgentEvent::SessionsListed {
            sessions,
            next_cursor,
            append,
        } = ev
        {
            session_list.apply_listed(sessions, next_cursor, append);
        } else {
            panic!("expected SessionsListed");
        }
        assert!(session_list.find("s-old").unwrap().archived);

        req_tx
            .send(AgentRequest::UnarchiveSession {
                session_id: "s-old".into(),
            })
            .await
            .unwrap();
        let mut saw_unarchived = false;
        let mut saw_unarchive_list = false;
        while !(saw_unarchived && saw_unarchive_list) {
            let ev = ev_rx.recv().await.unwrap();
            match &ev {
                AgentEvent::SessionArchived {
                    session_id,
                    archived,
                } if session_id == "s-old" && !*archived => {
                    session_list.set_archived(session_id, *archived);
                    saw_unarchived = true;
                }
                AgentEvent::SessionsListed {
                    sessions,
                    next_cursor,
                    append,
                } if saw_unarchived => {
                    session_list.apply_listed(sessions.clone(), next_cursor.clone(), *append);
                    saw_unarchive_list = true;
                }
                _ => {}
            }
            thread.apply_event(&ev);
        }
        assert!(!session_list.find("s-old").unwrap().archived);

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_end_to_end_agent_owned_terminal_streaming_and_cancel() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CancelTerminalResponse, CloseSessionRequest, CloseSessionResponse,
        InitializeResponse, ListSessionsResponse, NewSessionResponse, PromptRequest,
        PromptResponse, SessionCapabilities, SessionId, TerminalCancelCapabilities,
        TerminalCapabilities, TerminalExitStatus, TerminalOutput, TerminalOutputChunk,
        TerminalSize, TerminalUpdate,
    };
    use std::num::NonZeroU16;

    smol::block_on(async {
        let (client_ch, agent_ch) = agent_client_protocol::Channel::duplex();
        let cancelled_term_id = Arc::new(Mutex::new(None::<String>));
        let cancelled_slot = cancelled_term_id.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-terminal-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-terminal-agent", "0.1.0"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-term")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        let sid = req.session_id.clone();
                        responder.respond(PromptResponse::new("u-term"))?;
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::TerminalUpdate(
                                TerminalUpdate::new("term-42")
                                    .command("cargo test")
                                    .size(TerminalSize::new(
                                        NonZeroU16::new(80).unwrap(),
                                        NonZeroU16::new(24).unwrap(),
                                    ))
                                    .capabilities(
                                        TerminalCapabilities::new()
                                            .cancel(TerminalCancelCapabilities::new()),
                                    ),
                            ),
                        ));
                        let chunk_b64 = base64::engine::general_purpose::STANDARD
                            .encode(b"\x1b[32mrunning 1 test\x1b[0m\n");
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::TerminalOutputChunk(TerminalOutputChunk::new(
                                "term-42", chunk_b64,
                            )),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: CancelTerminalRequest,
                                responder: Responder<CancelTerminalResponse>,
                                cx: ConnectionTo<Client>| {
                        *cancelled_slot.lock().unwrap() = Some(req.terminal_id.to_string());
                        let snap_b64 =
                            base64::engine::general_purpose::STANDARD.encode(b"cancelled output\n");
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            req.session_id,
                            SessionUpdate::TerminalUpdate(
                                TerminalUpdate::new(req.terminal_id)
                                    .output(TerminalOutput::new(snap_b64))
                                    .exit_status(TerminalExitStatus::new().signal("SIGTERM"))
                                    .capabilities(TerminalCapabilities::new()),
                            ),
                        ));
                        responder.respond(CancelTerminalResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let cwd = std::env::current_dir().unwrap();

        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-terminal-agent",
                Vec::new(),
                cwd,
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        let mut thread = crate::thread::AcpThread::new();

        // Wait for Connected before prompting
        loop {
            let ev = match ev_rx.recv().await {
                Ok(ev) => ev,
                Err(e) => panic!(
                    "ev_rx closed ({e}); client_err={:?}",
                    client_task.await.err()
                ),
            };
            let is_connected = matches!(ev, AgentEvent::Connected { .. });
            thread.apply_event(&ev);
            if is_connected {
                break;
            }
        }

        req_tx
            .send(AgentRequest::Prompt {
                session_id: None,
                content: "run tests".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let mut saw_chunk = false;
        while !saw_chunk {
            let ev = ev_rx.recv().await.unwrap();
            if matches!(
                unwrap_session_event(&ev),
                AgentEvent::TerminalOutputChunk { .. }
            ) {
                saw_chunk = true;
            }
            thread.apply_event(&ev);
        }
        let term = thread.terminal("term-42").expect("terminal tracked");
        assert_eq!(term.command.as_deref(), Some("cargo test"));
        assert!(term.cancellable);
        assert!(term.is_running());
        assert_eq!(term.buffer.plain_text(), "running 1 test");

        // Send terminal/cancel -> agent responds with SIGTERM exit + replacement snapshot
        req_tx
            .send(AgentRequest::CancelTerminal {
                session_id: None,
                terminal_id: "term-42".into(),
            })
            .await
            .unwrap();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let exited = matches!(
                unwrap_session_event(&ev),
                AgentEvent::TerminalUpdated {
                    exit_status: FieldPatch::Set(_),
                    ..
                }
            );
            thread.apply_event(&ev);
            if exited {
                break;
            }
        }

        assert_eq!(
            cancelled_term_id.lock().unwrap().as_deref(),
            Some("term-42")
        );
        let term = thread.terminal("term-42").unwrap();
        assert!(!term.is_running());
        assert!(!term.cancellable);
        assert_eq!(term.buffer.plain_text(), "cancelled output");
        assert_eq!(
            term.exit_status.as_ref().unwrap().display_label(),
            "signal SIGTERM"
        );

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_end_to_end_agent_skills_and_mcp_over_acp() {
    use std::collections::BTreeMap;

    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, IdleStateUpdate,
        Implementation, InitializeRequest, InitializeResponse, ListSessionsResponse,
        McpAcpCapabilities, McpCapabilities, McpError, MessageMcpRequest, MessageMcpResponse,
        NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse,
        PromptSkillCapabilities, SessionCapabilities, SessionId, SessionUpdate, Skill, StateUpdate,
        StopReason,
    };
    use agent_client_protocol::{Agent, Channel, Client};
    use serde_json::json;

    smol::block_on(async {
        let (client_transport, agent_transport) = Channel::duplex();
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

        let bridge = McpAcpBridge::new();
        let in_proc_server =
            bridge.register_in_process("inproc-tools", |req| match req.method.as_str() {
                "tools/list" => {
                    MessageMcpResponse::success(json!({ "tools": [{ "name": "read_pdf" }] }))
                }
                "tools/broken" => {
                    MessageMcpResponse::error(McpError::new(-32000, "simulated tool failure"))
                }
                other => MessageMcpResponse::error(McpError::new(
                    -32601,
                    format!("unknown method {other}"),
                )),
            });
        let in_proc_server_id = in_proc_server.server_id.clone();

        let saw_client_skill_cap = Arc::new(Mutex::new(false));
        let saw_acp_mcp_server = Arc::new(Mutex::new(false));
        let received_skills: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mcp_list_ok = Arc::new(Mutex::new(false));
        let mcp_err_ok = Arc::new(Mutex::new(false));

        let saw_client_skill_cap_cb = Arc::clone(&saw_client_skill_cap);
        let saw_acp_mcp_server_cb = Arc::clone(&saw_acp_mcp_server);
        let received_skills_cb = Arc::clone(&received_skills);
        let mcp_list_ok_cb = Arc::clone(&mcp_list_ok);
        let mcp_err_ok_cb = Arc::clone(&mcp_err_ok);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-skills-mcp-agent")
                .on_receive_request(
                    async move |req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let has_skill_cap = req
                            .capabilities
                            .session
                            .as_ref()
                            .and_then(|s| s.commands.as_ref())
                            .and_then(|c| c.skill.as_ref())
                            .is_some();
                        *saw_client_skill_cap_cb.lock().unwrap() = has_skill_cap;
                        let caps = AgentCapabilities::new().session(
                            SessionCapabilities::new()
                                .mcp(McpCapabilities::new().acp(McpAcpCapabilities::new()))
                                .prompt(
                                    PromptCapabilities::new().skill(PromptSkillCapabilities::new()),
                                ),
                        );
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("SkillMcpAgent", "2.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        let has_acp_mcp = req
                            .mcp_servers
                            .iter()
                            .any(|s| matches!(s, McpServer::Acp(a) if a.name == "stdio-tunnel"));
                        *saw_acp_mcp_server_cb.lock().unwrap() = has_acp_mcp;
                        let skill = AvailableCommand::Skill(
                            Skill::new("pdf-processing", "Extract text and tables from PDFs")
                                .path(AbsolutePath::new("/skills/pdf-processing/SKILL.md")),
                        );
                        responder.respond(
                            NewSessionResponse::new(SessionId::new("s-skills-mcp"))
                                .available_commands(vec![skill]),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        let skills: Vec<String> = req
                            .prompt
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Skill(s) => Some(s.name.clone()),
                                _ => None,
                            })
                            .collect();
                        *received_skills_cb.lock().unwrap() = skills;

                        responder.respond(PromptResponse::new("msg-skills-1"))?;

                        let sid = req.session_id.clone();
                        let server_id = in_proc_server_id.clone();
                        let mcp_list_ok_task = Arc::clone(&mcp_list_ok_cb);
                        let mcp_err_ok_task = Arc::clone(&mcp_err_ok_cb);
                        let cx_task = cx.clone();
                        cx.spawn(async move {
                            // Tunnel two MCP-over-ACP requests to the client bridge
                            let list_resp = cx_task
                                .send_request(MessageMcpRequest::new(
                                    server_id.clone(),
                                    "mcp-req-1",
                                    "tools/list",
                                ))
                                .block_task()
                                .await?;
                            if let MessageMcpResponse::Result { result, .. } = list_resp {
                                *mcp_list_ok_task.lock().unwrap() =
                                    result == json!({ "tools": [{ "name": "read_pdf" }] });
                            }

                            let err_resp = cx_task
                                .send_request(MessageMcpRequest::new(
                                    server_id,
                                    "mcp-req-2",
                                    "tools/broken",
                                ))
                                .block_task()
                                .await?;
                            if let MessageMcpResponse::Error { error, .. } = err_resp {
                                *mcp_err_ok_task.lock().unwrap() = error.code == -32000;
                            }

                            cx_task.send_notification(UpdateSessionNotification::new(
                                sid,
                                SessionUpdate::StateUpdate(StateUpdate::Idle(
                                    IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                                )),
                            ))?;
                            Ok(())
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let setup = SessionSetupOptions {
            meta: None,
            additional_directories: vec![],
            system_prompt: None,
            system_prompt_mode: crate::services::agent::SystemPromptModeUi::Append,
            initial_config_options: Vec::new(),
            defer_initial_session: false,
            mcp_servers: vec![McpServerConfig::Acp {
                name: "stdio-tunnel".into(),
                command: PathBuf::from("/usr/bin/mcp-stdio"),
                args: vec![],
                env: BTreeMap::new(),
            }],
            workspace_mcp: None,
            local_tools: false,
            local_tools_trust_agent: false,
            secret_refs: Vec::new(),
            hooks: None,
            hub: None,
            joins_only: false,
        };

        let client_task = smol::spawn(async move {
            run_connection_with_transport_and_bridge(
                client_transport,
                "mock-skills-mcp-agent",
                vec![],
                PathBuf::from("/workspace"),
                setup,
                bridge,
                &req_rx,
                &ev_tx,
            )
            .await
        });

        let mut thread = crate::thread::AcpThread::new();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let is_connected = matches!(ev, AgentEvent::Connected { .. });
            thread.apply_event(&ev);
            if is_connected {
                break;
            }
        }

        assert!(
            *saw_client_skill_cap.lock().unwrap(),
            "client should advertise commands.skill capability"
        );
        assert!(
            *saw_acp_mcp_server.lock().unwrap(),
            "session/new should include registered McpServer::Acp"
        );
        assert!(thread.capabilities().can_mcp_acp);
        assert!(thread.capabilities().prompt.skill);
        assert_eq!(thread.available_commands().len(), 1);
        assert!(thread.available_commands()[0].is_skill);
        assert_eq!(thread.available_commands()[0].name, "pdf-processing");

        req_tx
            .send(AgentRequest::Prompt {
                session_id: None,
                content: "Summarize report.pdf".into(),
                files: vec![],
                skills: vec!["pdf-processing".into()],
            })
            .await
            .unwrap();

        let mut handled_mcp_methods: Vec<(String, bool)> = Vec::new();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            if let AgentEvent::McpMessageHandled {
                method, is_error, ..
            } = &ev
            {
                handled_mcp_methods.push((method.clone(), *is_error));
            }
            let is_idle = matches!(
                unwrap_session_event(&ev),
                AgentEvent::SessionState(SessionActivity::Idle { .. })
            );
            thread.apply_event(&ev);
            if is_idle {
                break;
            }
        }

        assert_eq!(
            *received_skills.lock().unwrap(),
            vec!["pdf-processing".to_string()]
        );
        assert!(
            *mcp_list_ok.lock().unwrap(),
            "tools/list should succeed over ACP"
        );
        assert!(
            *mcp_err_ok.lock().unwrap(),
            "tools/broken should return MCP error over ACP"
        );
        assert_eq!(
            handled_mcp_methods,
            vec![
                ("tools/list".to_string(), false),
                ("tools/broken".to_string(), true),
            ]
        );

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_end_to_end_subagent_routing_session_messages_and_cancel() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, ContentChunk,
        IdleStateUpdate, Implementation, InitializeRequest, InitializeResponse,
        ListSessionsResponse, NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
        RunningStateUpdate, SessionCancelCapabilities, SessionCapabilities, SessionId,
        SessionMessage, SessionMessageChunk, SessionReference, SessionUpdate, StateUpdate,
        StopReason, SubagentSessionCapabilities, SubagentUpdate, ToolCallContent, ToolCallStatus,
        ToolCallUpdate,
    };
    use agent_client_protocol::{Agent, Channel, Client};

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let cancelled_subagent = Arc::new(Mutex::new(None::<String>));
        let cancelled_subagent_cb = Arc::clone(&cancelled_subagent);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-subagent-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("SubagentDemo", "2.0.0"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-parent")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        let parent_sid = req.session_id.clone();
                        responder.respond(PromptResponse::new("u-parent-1"))?;

                        // 1. Announce child subagent on parent session
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            parent_sid.clone(),
                            SessionUpdate::SubagentUpdate(
                                SubagentUpdate::new("s-sub-1")
                                    .title("Research Worker")
                                    .description("Scan repository files")
                                    .state(StateUpdate::Running(RunningStateUpdate::new()))
                                    .capabilities(
                                        SubagentSessionCapabilities::new()
                                            .cancel(SessionCancelCapabilities::new()),
                                    ),
                            ),
                        ));

                        // 2. Link subagent from parent's tool call
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            parent_sid.clone(),
                            SessionUpdate::ToolCallUpdate(
                                ToolCallUpdate::new("tc-delegate")
                                    .title("Spawn Research Worker")
                                    .status(ToolCallStatus::InProgress)
                                    .content(vec![ToolCallContent::Session(
                                        SessionReference::new("s-sub-1"),
                                    )]),
                            ),
                        ));

                        // 3. Stream session_message + assistant output directly on child session
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            SessionId::new("s-sub-1"),
                            SessionUpdate::SessionMessage(
                                SessionMessage::new("sm-in-1")
                                    .sender_session_id(parent_sid.clone())
                                    .recipient_session_id(SessionId::new("s-sub-1")),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            SessionId::new("s-sub-1"),
                            SessionUpdate::SessionMessageChunk(SessionMessageChunk::new(
                                "sm-in-1",
                                ContentBlock::Text(TextContent::new("Inspect Cargo.toml")),
                            )),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            SessionId::new("s-sub-1"),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new("Found 12 crates.")),
                                "m-sub-1",
                            )),
                        ));

                        // 4. Child spawns a nested grandchild subagent `s-sub-1a`
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            SessionId::new("s-sub-1"),
                            SessionUpdate::SubagentUpdate(
                                SubagentUpdate::new("s-sub-1a").title("Deep Leaf").state(
                                    StateUpdate::Idle(
                                        IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                                    ),
                                ),
                            ),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            SessionId::new("s-sub-1a"),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new("Leaf done.")),
                                "m-leaf-1",
                            )),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_notification(
                    async move |notif: CancelSessionNotification, cx: ConnectionTo<Client>| {
                        let sid = notif.session_id.0.to_string();
                        *cancelled_subagent_cb.lock().unwrap() = Some(sid.clone());
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            SessionId::new("s-parent"),
                            SessionUpdate::SubagentUpdate(
                                SubagentUpdate::new(sid)
                                    .state(StateUpdate::Idle(
                                        IdleStateUpdate::new().stop_reason(StopReason::Cancelled),
                                    ))
                                    .capabilities(SubagentSessionCapabilities::new()),
                            ),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let cwd = std::env::current_dir().unwrap();

        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-subagent-agent",
                vec![],
                cwd,
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        let mut thread = crate::thread::AcpThread::new();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let is_connected = matches!(ev, AgentEvent::Connected { .. });
            thread.apply_event(&ev);
            if is_connected {
                break;
            }
        }

        req_tx
            .send(AgentRequest::Prompt {
                session_id: None,
                content: "Delegate research".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        // Wait until grandchild's message arrives
        loop {
            let ev = ev_rx.recv().await.unwrap();
            let saw_leaf_msg = matches!(
                unwrap_session_event(&ev),
                AgentEvent::SubagentEvent { session_id, event }
                    if session_id == "s-sub-1a"
                        && matches!(event.as_ref(), AgentEvent::AgentMessageChunk { .. })
            );
            thread.apply_event(&ev);
            if saw_leaf_msg {
                break;
            }
        }

        let child = thread.find_thread("s-sub-1").expect("child tracked");
        assert_eq!(child.title(), Some("Research Worker"));
        assert_eq!(child.description(), Some("Scan repository files"));
        assert!(child.is_running());
        assert!(child.can_cancel());
        assert_eq!(child.entries().len(), 2);

        let leaf = thread.find_thread("s-sub-1a").expect("grandchild tracked");
        assert_eq!(leaf.title(), Some("Deep Leaf"));
        assert_eq!(leaf.entries().len(), 1);

        // Cancel the child subagent -> delivers session/cancel("s-sub-1")
        req_tx
            .send(AgentRequest::CancelSubagent {
                session_id: "s-sub-1".into(),
            })
            .await
            .unwrap();

        loop {
            let ev = ev_rx.recv().await.unwrap();
            let child_stopped = matches!(
                unwrap_session_event(&ev),
                AgentEvent::SubagentUpdated {
                    session_id,
                    state: FieldPatch::Set(SessionActivity::Idle { .. }),
                    ..
                } if session_id == "s-sub-1"
            );
            thread.apply_event(&ev);
            if child_stopped {
                break;
            }
        }

        assert_eq!(
            cancelled_subagent.lock().unwrap().as_deref(),
            Some("s-sub-1")
        );
        let child = thread.find_thread("s-sub-1").unwrap();
        assert!(!child.is_running());
        assert!(!child.can_cancel());

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_end_to_end_multi_session_concurrent_streaming_and_close() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, ContentChunk,
        IdleStateUpdate, Implementation, InitializeRequest, InitializeResponse,
        ListSessionsResponse, NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
        SessionCapabilities, SessionId, SessionUpdate, StateUpdate, StopReason,
    };
    use agent_client_protocol::{Agent, Channel, Client};

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let next_sid = Arc::new(AtomicU64::new(1));
        let closed_sessions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let next_sid_cb = Arc::clone(&next_sid);
        let closed_sessions_cb = Arc::clone(&closed_sessions);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-multi-session-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("MultiSessionAgent", "2.0.0"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        let n = next_sid_cb.fetch_add(1, Ordering::Relaxed);
                        responder.respond(NewSessionResponse::new(SessionId::new(format!("s-{n}"))))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        let sid = req.session_id.clone();
                        let sid_str = sid.0.to_string();
                        responder.respond(PromptResponse::new(format!("u-{sid_str}")))?;
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                ContentBlock::Text(TextContent::new(format!(
                                    "reply for {sid_str}"
                                ))),
                                format!("m-{sid_str}"),
                            )),
                        ));
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::StateUpdate(StateUpdate::Idle(
                                IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                            )),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        closed_sessions_cb
                            .lock()
                            .unwrap()
                            .push(req.session_id.0.to_string());
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let cwd = std::env::current_dir().unwrap();

        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-multi-session-agent",
                vec![],
                cwd,
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        let mut threads: HashMap<String, crate::thread::AcpThread> = HashMap::new();

        // 1. Initial session s-1 opens on connect
        loop {
            let ev = ev_rx.recv().await.unwrap();
            if let AgentEvent::Connected { ref session_id, .. } = ev {
                let mut t = crate::thread::AcpThread::new();
                t.apply_event(&ev);
                threads.insert(session_id.clone(), t);
                break;
            }
        }
        assert!(threads.contains_key("s-1"));

        // 2. Create second session s-2 -> s-1 must NOT be closed
        req_tx
            .send(AgentRequest::NewSession {
                cwd: None,
                setup: SessionSetupOptions::default(),
                delegation_id: None,
            })
            .await
            .unwrap();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            if let AgentEvent::SessionCreated { ref session_id, .. } = ev {
                let mut t = crate::thread::AcpThread::new();
                t.apply_event(&ev);
                threads.insert(session_id.clone(), t);
                break;
            }
        }
        assert!(threads.contains_key("s-2"));
        assert!(
            closed_sessions.lock().unwrap().is_empty(),
            "creating s-2 must keep s-1 open"
        );

        // 3. Send prompts concurrently to s-1 AND s-2 -> verify isolated routing
        req_tx
            .send(AgentRequest::Prompt {
                session_id: Some("s-1".into()),
                content: "hello one".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();
        req_tx
            .send(AgentRequest::Prompt {
                session_id: Some("s-2".into()),
                content: "hello two".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let mut idle_sessions: HashSet<String> = HashSet::new();
        while idle_sessions.len() < 2 {
            let ev = ev_rx.recv().await.unwrap();
            if let AgentEvent::SessionEvent {
                ref session_id,
                ref event,
            } = ev
            {
                if let Some(t) = threads.get_mut(session_id) {
                    t.apply_event(&ev);
                }
                if matches!(
                    event.as_ref(),
                    AgentEvent::SessionState(SessionActivity::Idle { .. })
                ) {
                    idle_sessions.insert(session_id.clone());
                }
            }
        }

        let s1_text = match &threads["s-1"].entries()[0] {
            crate::thread::ThreadEntry::Assistant(a) => a.chunks[0].content().to_string(),
            other => panic!("expected assistant entry in s-1, got {other:?}"),
        };
        let s2_text = match &threads["s-2"].entries()[0] {
            crate::thread::ThreadEntry::Assistant(a) => a.chunks[0].content().to_string(),
            other => panic!("expected assistant entry in s-2, got {other:?}"),
        };
        assert_eq!(s1_text, "reply for s-1");
        assert_eq!(s2_text, "reply for s-2");

        // 4. Explicitly close s-1 -> closes only s-1 while s-2 stays open
        req_tx
            .send(AgentRequest::CloseSession {
                session_id: "s-1".into(),
            })
            .await
            .unwrap();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            if matches!(ev, AgentEvent::SessionClosed { ref session_id } if session_id == "s-1") {
                break;
            }
        }
        assert_eq!(*closed_sessions.lock().unwrap(), vec!["s-1".to_string()]);

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_mid_rpc_elicitation_does_not_deadlock_worker() {
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, ElicitationFormMode,
        ElicitationRequestScope, ElicitationSchema, ElicitationScope, InitializeResponse,
        ListSessionsResponse, LoginAuthResponse, NewSessionResponse, PromptCapabilities, RequestId,
        SessionCapabilities, SessionId, StringPropertySchema,
    };

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let authed = Arc::new(Mutex::new(false));
        let authed_new = authed.clone();
        let authed_login = authed.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-reentrant-auth-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new()
                            .session(SessionCapabilities::new().prompt(PromptCapabilities::new()));
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-reentrant-auth-agent", "1.0.0"),
                            )
                            .capabilities(caps)
                            .auth_methods(vec![AuthMethod::Agent(AuthMethodAgent::new(
                                "api-key", "API Key",
                            ))]),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        if !*authed_new.lock().unwrap() {
                            return responder
                                .respond_with_error(agent_client_protocol::Error::auth_required());
                        }
                        responder.respond(NewSessionResponse::new(SessionId::new("s-authed")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: LoginAuthRequest,
                                responder: Responder<LoginAuthResponse>,
                                cx: ConnectionTo<Client>| {
                        // Re-entrant elicitation sent *before* completing `auth/login`.
                        // With a blocking cmd_rx loop this deadlocks permanently.
                        let authed_cb = authed_login.clone();
                        let cx_elicit = cx.clone();
                        cx.spawn(async move {
                            let mut schema = ElicitationSchema::new().title("Enter API Key");
                            schema.properties.insert(
                                "token".into(),
                                ElicitationPropertySchema::String(
                                    StringPropertySchema::new().title("Token"),
                                ),
                            );
                            let elicit = CreateElicitationRequest::new(
                                ElicitationMode::Form(ElicitationFormMode::new(
                                    ElicitationScope::Request(ElicitationRequestScope::new(
                                        RequestId::Str("login-1".into()),
                                    )),
                                    schema,
                                )),
                                "Provide your API key",
                            );
                            let resp = cx_elicit.send_request(elicit).block_task().await?;
                            assert!(matches!(resp.action, ElicitationAction::Accept(_)));
                            *authed_cb.lock().unwrap() = true;
                            responder.respond(LoginAuthResponse::new())
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let cwd = std::env::current_dir().unwrap();

        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-reentrant-auth-agent",
                vec![],
                cwd,
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        // 1. Expect initial AuthRequired
        loop {
            let ev = ev_rx.recv().await.unwrap();
            if matches!(ev, AgentEvent::AuthRequired { .. }) {
                break;
            }
        }

        // 2. Start auth/login -> agent emits request-scoped elicitation mid-RPC
        req_tx
            .send(AgentRequest::Authenticate {
                method_id: "api-key".into(),
                method_name: "API Key".into(),
            })
            .await
            .unwrap();

        let elicit_id = loop {
            let ev = smol::future::race(async { Some(ev_rx.recv().await.unwrap()) }, async {
                smol::Timer::after(Duration::from_secs(3)).await;
                None
            })
            .await
            .expect("timed out waiting for mid-auth elicitation");
            if let AgentEvent::ElicitationRequested(pending) = ev {
                break pending.request_id;
            }
        };

        // 3. Answer the elicitation while `auth/login` is still in flight -> must NOT deadlock!
        req_tx
            .send(AgentRequest::RespondElicitation {
                request_id: elicit_id,
                decision: ElicitationDecision::Accept(
                    [("token".into(), serde_json::json!("sk-secret"))]
                        .into_iter()
                        .collect(),
                ),
            })
            .await
            .unwrap();

        let connected_sid = loop {
            let ev = smol::future::race(async { Some(ev_rx.recv().await.unwrap()) }, async {
                smol::Timer::after(Duration::from_secs(3)).await;
                None
            })
            .await
            .expect("timed out waiting for Connected after mid-auth elicitation");
            if let AgentEvent::Connected { session_id, .. } = ev {
                break session_id;
            }
        };
        assert_eq!(connected_sid, "s-authed");

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_session_scoped_elicitation_and_subagent_permission_and_cancel_routing() {
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CancelTerminalResponse, CancelToolCallResponse, CloseSessionRequest,
        CloseSessionResponse, ElicitationFormMode, ElicitationSchema, ElicitationScope,
        ElicitationSessionScope, InitializeResponse, ListSessionsResponse, NewSessionResponse,
        PermissionOption, PermissionOptionId, PromptCapabilities, PromptRequest, PromptResponse,
        SessionCapabilities, SessionId, StringPropertySchema, SubagentUpdate,
        ToolCallPermissionSubject,
    };

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let next_sid = Arc::new(AtomicU64::new(1));
        let sid_counter = next_sid.clone();
        let cancelled_tool_calls: Arc<Mutex<Vec<(String, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cancelled_terminals: Arc<Mutex<Vec<(String, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let tc_log = cancelled_tool_calls.clone();
        let term_log = cancelled_terminals.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-routing-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new()
                            .session(SessionCapabilities::new().prompt(PromptCapabilities::new()));
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-routing-agent", "1.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        let id = format!("s-{}", sid_counter.fetch_add(1, Ordering::Relaxed));
                        responder.respond(NewSessionResponse::new(SessionId::new(id)))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        let sid = req.session_id.clone();
                        responder.respond(PromptResponse::new("u-1"))?;

                        // Announce subagent `sub-1` under `s-1`
                        let _ = cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::SubagentUpdate(
                                SubagentUpdate::new(SessionId::new("sub-1"))
                                    .state(StateUpdate::Running(RunningStateUpdate::new())),
                            ),
                        ));

                        // Trigger a session-scoped elicitation targeting `s-1`
                        let cx_elicit = cx.clone();
                        let sid_elicit = sid.clone();
                        let _ = cx.spawn(async move {
                            let mut schema = ElicitationSchema::new().title("Confirm Target");
                            schema.properties.insert(
                                "branch".into(),
                                ElicitationPropertySchema::String(
                                    StringPropertySchema::new().title("Branch"),
                                ),
                            );
                            let req = CreateElicitationRequest::new(
                                ElicitationMode::Form(ElicitationFormMode::new(
                                    ElicitationScope::Session(ElicitationSessionScope::new(
                                        sid_elicit,
                                    )),
                                    schema,
                                )),
                                "Pick target branch",
                            );
                            let _ = cx_elicit.send_request(req).block_task().await;
                            Ok(())
                        });

                        // Trigger a permission with a ToolCall subject on subagent `sub-1`
                        let cx_perm = cx.clone();
                        let _ = cx.spawn(async move {
                            let perm = RequestPermissionRequest::new(
                                SessionId::new("sub-1"),
                                "Run subagent tool",
                                vec![PermissionOption::new(
                                    PermissionOptionId::new("allow"),
                                    "Allow",
                                    PermissionOptionKind::AllowOnce,
                                )],
                            )
                            .subject(
                                RequestPermissionSubject::ToolCall(Box::new(
                                    ToolCallPermissionSubject::new(
                                        ToolCallUpdate::new(ToolCallId::new("tc-sub"))
                                            .title("Subagent Read")
                                            .status(ToolCallStatus::Pending),
                                    ),
                                )),
                            );
                            let _ = cx_perm.send_request(perm).block_task().await;
                            Ok(())
                        });

                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: CancelToolCallRequest,
                                responder: Responder<CancelToolCallResponse>,
                                _cx: ConnectionTo<Client>| {
                        tc_log
                            .lock()
                            .unwrap()
                            .push((req.session_id.0.to_string(), req.tool_call_id.0.to_string()));
                        responder.respond(CancelToolCallResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: CancelTerminalRequest,
                                responder: Responder<CancelTerminalResponse>,
                                _cx: ConnectionTo<Client>| {
                        term_log
                            .lock()
                            .unwrap()
                            .push((req.session_id.0.to_string(), req.terminal_id.0.to_string()));
                        responder.respond(CancelTerminalResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let cwd = std::env::current_dir().unwrap();

        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-routing-agent",
                vec![],
                cwd,
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        // Connect -> s-1
        loop {
            if matches!(ev_rx.recv().await.unwrap(), AgentEvent::Connected { .. }) {
                break;
            }
        }
        // Prompt s-1 to trigger session-scoped elicitation + subagent tool-call permission
        req_tx
            .send(AgentRequest::Prompt {
                session_id: Some("s-1".into()),
                content: "run".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let mut saw_scoped_elicitation = false;
        let mut saw_subagent_tool_call = false;
        let mut saw_root_tool_call_leak = false;
        let mut saw_permission_on_root = false;

        while !(saw_scoped_elicitation && saw_subagent_tool_call && saw_permission_on_root) {
            let ev = smol::future::race(async { Some(ev_rx.recv().await.unwrap()) }, async {
                smol::Timer::after(Duration::from_secs(3)).await;
                None
            })
            .await
            .expect("timed out waiting for routed events");
            match ev {
                AgentEvent::SessionEvent {
                    ref session_id,
                    ref event,
                } if session_id == "s-1" => match event.as_ref() {
                    AgentEvent::ElicitationRequested(pending) => {
                        saw_scoped_elicitation = true;
                        req_tx
                            .send(AgentRequest::RespondElicitation {
                                request_id: pending.request_id,
                                decision: ElicitationDecision::Decline,
                            })
                            .await
                            .unwrap();
                    }
                    AgentEvent::PermissionRequested(perm) => {
                        saw_permission_on_root = true;
                        req_tx
                            .send(AgentRequest::RespondPermission {
                                request_id: perm.request_id,
                                decision: PermissionDecision::Selected("allow".into()),
                            })
                            .await
                            .unwrap();
                    }
                    AgentEvent::ToolCallUpdate { id, .. } if id == "tc-sub" => {
                        saw_root_tool_call_leak = true;
                    }
                    AgentEvent::SubagentEvent {
                        session_id: sub_sid,
                        event: sub_ev,
                    } if sub_sid == "sub-1" => {
                        if matches!(
                            sub_ev.as_ref(),
                            AgentEvent::ToolCallUpdate { id, .. } if id == "tc-sub"
                        ) {
                            saw_subagent_tool_call = true;
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        assert!(saw_scoped_elicitation);
        assert!(saw_subagent_tool_call);
        assert!(
            !saw_root_tool_call_leak,
            "subagent permission ToolCall subject must NOT leak into root session"
        );

        // Cancel a tool call and a terminal inside subagent `sub-1`
        req_tx
            .send(AgentRequest::CancelToolCall {
                session_id: Some("sub-1".into()),
                tool_call_id: "tc-sub".into(),
            })
            .await
            .unwrap();
        req_tx
            .send(AgentRequest::CancelTerminal {
                session_id: Some("sub-1".into()),
                terminal_id: "term-sub".into(),
            })
            .await
            .unwrap();

        // Give the spawned cancel RPCs a moment to reach the mock agent.
        for _ in 0..50 {
            if !cancelled_tool_calls.lock().unwrap().is_empty()
                && !cancelled_terminals.lock().unwrap().is_empty()
            {
                break;
            }
            smol::Timer::after(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *cancelled_tool_calls.lock().unwrap(),
            vec![("sub-1".to_string(), "tc-sub".to_string())]
        );
        assert_eq!(
            *cancelled_terminals.lock().unwrap(),
            vec![("sub-1".to_string(), "term-sub".to_string())]
        );

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn test_end_to_end_auth_status_session_status_options_and_llm_providers() {
    use agent_client_protocol::v2::schema::{
        AgentAuthCapabilities, AgentCapabilities, AuthAccount, AuthState, AuthStatusCapabilities,
        AuthStatusRequest, AuthStatusResponse, AuthStatusUpdateNotification, AvailableCommand,
        CloseSessionRequest, CloseSessionResponse, DisableProviderRequest, DisableProviderResponse,
        InitializeResponse, ListProvidersRequest, ListProvidersResponse, ListSessionsResponse,
        LlmProtocol, NewSessionRequest, NewSessionResponse, ProviderCurrentConfig, ProviderInfo,
        ProvidersCapabilities, SessionCapabilities, SessionOptionsCapabilities,
        SessionOptionsRequest, SessionOptionsResponse, SessionStatus, SessionStatusCapabilities,
        SessionStatusRequest, SessionStatusResponse, SetProviderRequest, SetProviderResponse,
    };

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

        let providers_state = Arc::new(Mutex::new(vec![
            ProviderInfo::new(
                "main",
                vec![LlmProtocol::Anthropic, LlmProtocol::OpenAi],
                true,
                Some(ProviderCurrentConfig::new(
                    LlmProtocol::Anthropic,
                    "https://api.anthropic.com",
                )),
            ),
            ProviderInfo::new(
                "secondary",
                vec![LlmProtocol::OpenAi],
                false,
                Some(ProviderCurrentConfig::new(
                    LlmProtocol::OpenAi,
                    "https://api.openai.com/v1",
                )),
            ),
        ]));
        let providers_list_state = Arc::clone(&providers_state);
        let providers_set_state = Arc::clone(&providers_state);
        let providers_disable_state = Arc::clone(&providers_state);
        let captured_headers: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_headers_cb = Arc::clone(&captured_headers);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-ext-v2-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new()
                            .auth(
                                AgentAuthCapabilities::new().status(AuthStatusCapabilities::new()),
                            )
                            .providers(ProvidersCapabilities::new())
                            .session(
                                SessionCapabilities::new()
                                    .status(SessionStatusCapabilities::new())
                                    .options(SessionOptionsCapabilities::new()),
                            );
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("ExtV2Agent", "2.1.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-ext-1")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: AuthStatusRequest,
                                responder: Responder<AuthStatusResponse>,
                                cx: ConnectionTo<Client>| {
                        responder.respond(
                            AuthStatusResponse::new(AuthState::Authenticated).accounts(vec![
                                AuthAccount::new("Claude Max")
                                    .email("dev@example.com".to_string())
                                    .active(true),
                            ]),
                        )?;
                        // Also push a live `auth/status_update` notification.
                        let _ = cx.send_notification(
                            AuthStatusUpdateNotification::new(AuthState::Authenticated).accounts(
                                vec![
                                    AuthAccount::new("Anthropic API")
                                        .organization("Acme".to_string())
                                        .active(true),
                                ],
                            ),
                        );
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: SessionStatusRequest,
                                responder: Responder<SessionStatusResponse>,
                                _cx: ConnectionTo<Client>| {
                        let status = if req.session_id.0.as_ref() == "s-ext-1" {
                            SessionStatus::Open
                        } else {
                            SessionStatus::Saved
                        };
                        responder.respond(SessionStatusResponse::new(status))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: SessionOptionsRequest,
                                responder: Responder<SessionOptionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(SessionOptionsResponse::new().available_commands(vec![
                            AvailableCommand::Command(
                                agent_client_protocol::v2::schema::Command::new(
                                    "review",
                                    "Review code",
                                ),
                            ),
                        ]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListProvidersRequest,
                                responder: Responder<ListProvidersResponse>,
                                _cx: ConnectionTo<Client>| {
                        let current = providers_list_state.lock().unwrap().clone();
                        responder.respond(ListProvidersResponse::new(current))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: SetProviderRequest,
                                responder: Responder<SetProviderResponse>,
                                _cx: ConnectionTo<Client>| {
                        *captured_headers_cb.lock().unwrap() = req
                            .headers
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        let mut guard = providers_set_state.lock().unwrap();
                        if let Some(p) = guard
                            .iter_mut()
                            .find(|p| p.provider_id.0.as_ref() == req.provider_id.0.as_ref())
                        {
                            p.current =
                                Some(ProviderCurrentConfig::new(req.api_type, req.base_url));
                        }
                        responder.respond(SetProviderResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: DisableProviderRequest,
                                responder: Responder<DisableProviderResponse>,
                                _cx: ConnectionTo<Client>| {
                        let mut guard = providers_disable_state.lock().unwrap();
                        if let Some(p) = guard
                            .iter_mut()
                            .find(|p| p.provider_id.0.as_ref() == req.provider_id.0.as_ref())
                        {
                            p.current = None;
                        }
                        responder.respond(DisableProviderResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_transport,
                "mock-ext-v2-agent",
                vec![],
                PathBuf::from("/workspace"),
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        // 1. Wait for Connected + auto-fetched AuthStatusUpdated + auto-fetched ProvidersListed
        let mut saw_connected_caps = false;
        let mut saw_auth_status_update = false;
        let mut initial_providers = Vec::new();
        for _ in 0..30 {
            let ev = ev_rx.recv().await.unwrap();
            match ev {
                AgentEvent::Connected { capabilities, .. } => {
                    assert!(capabilities.can_auth_status);
                    assert!(capabilities.can_session_status);
                    assert!(capabilities.can_session_options);
                    assert!(capabilities.can_llm_providers);
                    saw_connected_caps = true;
                }
                AgentEvent::AuthStatusUpdated(status) => {
                    if status.accounts.iter().any(|a| {
                        a.label == "Anthropic API" && a.organization.as_deref() == Some("Acme")
                    }) {
                        saw_auth_status_update = true;
                    }
                }
                AgentEvent::ProvidersListed(list) => {
                    initial_providers = list;
                }
                _ => {}
            }
            if saw_connected_caps && saw_auth_status_update && initial_providers.len() == 2 {
                break;
            }
        }
        assert!(saw_connected_caps);
        assert!(saw_auth_status_update);
        assert_eq!(initial_providers.len(), 2);

        // 2. Query session/status and session/options
        req_tx
            .send(AgentRequest::QuerySessionStatus {
                session_id: "s-ext-1".into(),
            })
            .await
            .unwrap();
        req_tx
            .send(AgentRequest::QuerySessionOptions {
                cwd: PathBuf::from("/workspace"),
                additional_directories: vec![],
                session_id: None,
            })
            .await
            .unwrap();

        let mut saw_session_status = false;
        let mut saw_session_options = false;
        for _ in 0..20 {
            match ev_rx.recv().await.unwrap() {
                AgentEvent::SessionStatusReported { session_id, status } => {
                    assert_eq!(session_id, "s-ext-1");
                    assert_eq!(status, crate::services::agent::SessionStatusUi::Open);
                    saw_session_status = true;
                }
                AgentEvent::SessionOptionsLoaded {
                    available_commands, ..
                } => {
                    assert_eq!(available_commands.len(), 1);
                    assert_eq!(available_commands[0].name, "review");
                    saw_session_options = true;
                }
                _ => {}
            }
            if saw_session_status && saw_session_options {
                break;
            }
        }
        assert!(saw_session_status);
        assert!(saw_session_options);

        // 3. Configure provider via `providers/set` and disable optional provider via `providers/disable`
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer sk-proxy".to_string());
        req_tx
            .send(AgentRequest::SetProvider {
                provider_id: "main".into(),
                api_type: crate::services::agent::LlmProtocolUi::OpenAi,
                base_url: "https://proxy.example.com/v1".into(),
                headers,
            })
            .await
            .unwrap();

        let updated = loop {
            if let AgentEvent::ProvidersListed(list) = ev_rx.recv().await.unwrap() {
                break list;
            }
        };
        let main_cur = updated[0].current.as_ref().expect("main configured");
        assert_eq!(
            main_cur.api_type,
            crate::services::agent::LlmProtocolUi::OpenAi
        );
        assert_eq!(main_cur.base_url, "https://proxy.example.com/v1");
        assert_eq!(
            *captured_headers.lock().unwrap(),
            vec![("Authorization".to_string(), "Bearer sk-proxy".to_string())]
        );

        req_tx
            .send(AgentRequest::DisableProvider {
                provider_id: "secondary".into(),
            })
            .await
            .unwrap();
        let after_disable = loop {
            if let AgentEvent::ProvidersListed(list) = ev_rx.recv().await.unwrap() {
                break list;
            }
        };
        assert!(after_disable[1].current.is_none());

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

/// Live end-to-end ACP v2 smoke test spawning the real `agentpool serve-acp` binary
/// with an isolated in-memory `TestModel` YAML config (zero API keys, zero LLM spend).
///
/// Run with:
/// `cargo test live_smoke -- --ignored --nocapture`
/// Or test another ACP v2 binary via:
/// `ACP_SMOKE_AGENT="claude-agent-acp" cargo test live_smoke -- --ignored --nocapture`
#[test]
#[ignore = "spawns live agentpool serve-acp subprocess; run with `cargo test live_smoke -- --ignored --nocapture`"]
fn live_smoke_real_agentpool_serve_acp_protocol() {
    use std::time::{Duration, Instant};

    use crate::services::agent::AgentLaunchTarget;

    let base_dir = std::env::temp_dir().join(format!(
        "agentpool-rs-live-smoke-proto-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    let ws_a = base_dir.join("repo-a");
    let ws_b = base_dir.join("repo-b");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();

    let cfg_path = base_dir.join("smoke_agent.yml");
    std::fs::write(
        &cfg_path,
        "storage:\n  providers:\n    - type: memory\nagents:\n  smoke_agent:\n    type: native\n    model: test\n",
    )
    .unwrap();

    let target = match std::env::var("ACP_SMOKE_AGENT") {
        Ok(cmd) if !cmd.trim().is_empty() => AgentLaunchTarget::CommandLine(cmd),
        _ => AgentLaunchTarget::Profile {
            name: "AgentPool TestModel".into(),
            command: PathBuf::from("agentpool"),
            args: vec![
                "serve-acp".into(),
                cfg_path.display().to_string(),
                "--agent".into(),
                "smoke_agent".into(),
                "--max-protocol".into(),
                "2".into(),
                "--no-skills".into(),
                "--debug-commands".into(),
            ],
            env: std::collections::BTreeMap::new(),
        },
    };

    smol::block_on(async move {
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

        let worker = smol::spawn(run_acp_worker(req_rx, ev_tx));

        req_tx
            .send(AgentRequest::Connect {
                target,
                cwd: ws_a.clone(),
                setup: SessionSetupOptions::default(),
            })
            .await
            .unwrap();

        async fn recv_timeout(
            ev_rx: &async_channel::Receiver<AgentEvent>,
            timeout: Duration,
        ) -> Option<AgentEvent> {
            smol::future::or(async { ev_rx.recv().await.ok() }, async {
                smol::Timer::after(timeout).await;
                None
            })
            .await
        }

        // 1. Handshake & Connected
        let deadline = Instant::now() + Duration::from_secs(30);
        let (first_sid, caps) = loop {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for Connected from live agent");
            match recv_timeout(&ev_rx, rem)
                .await
                .expect("worker exited before Connected")
            {
                AgentEvent::Connected {
                    agent_name,
                    agent_version,
                    session_id,
                    config_options,
                    available_commands,
                    capabilities,
                    ..
                } => {
                    eprintln!(
                        "[live-smoke] Connected: {agent_name} ({agent_version:?}) sid={session_id} opts={} cmds={} caps={capabilities:?}",
                        config_options.len(),
                        available_commands.len(),
                    );
                    break (session_id, capabilities);
                }
                AgentEvent::Error(err) => panic!("live agent returned error during connect: {err}"),
                AgentEvent::Disconnected { reason } => {
                    panic!("live agent disconnected during connect: {reason:?}")
                }
                other => eprintln!("[live-smoke] pre-connect event: {other:?}"),
            }
        };

        // 2. Real session/prompt streaming roundtrip
        let mut thread = crate::thread::AcpThread::new();
        thread.push_user_message("Hello from live ACP v2 smoke test", vec![]);
        req_tx
            .send(AgentRequest::Prompt {
                session_id: Some(first_sid.clone()),
                content: "Hello from live ACP v2 smoke test".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let prompt_deadline = Instant::now() + Duration::from_secs(30);
        let mut saw_assistant_output = false;
        let mut saw_idle = false;
        while Instant::now() < prompt_deadline {
            let rem = prompt_deadline.saturating_duration_since(Instant::now());
            let Some(ev) = recv_timeout(&ev_rx, rem).await else {
                break;
            };
            let inner = match &ev {
                AgentEvent::SessionEvent { event, .. } => event.as_ref(),
                other => other,
            };
            match inner {
                AgentEvent::AgentMessageChunk { text, .. } if !text.is_empty() => {
                    saw_assistant_output = true;
                }
                AgentEvent::AgentMessagePatch {
                    content: FieldPatch::Set(t),
                    ..
                } if !t.is_empty() => {
                    saw_assistant_output = true;
                }
                AgentEvent::SessionState(SessionActivity::Idle { .. }) if saw_assistant_output => {
                    saw_idle = true;
                }
                AgentEvent::Error(err) => panic!("live prompt failed: {err}"),
                _ => {}
            }
            thread.apply_event(inner);
            if saw_idle {
                break;
            }
        }
        assert!(
            saw_assistant_output,
            "expected live assistant output from TestModel; entries={:?}",
            thread.entries()
        );
        assert!(saw_idle, "expected SessionState::Idle after live prompt");
        eprintln!(
            "[live-smoke] Prompt turn settled cleanly (entries={})",
            thread.entries().len()
        );

        // 3. Multi-directory NewSession + ListSessions
        req_tx
            .send(AgentRequest::NewSession {
                cwd: Some(ws_b.clone()),
                setup: SessionSetupOptions::default(),
                delegation_id: None,
            })
            .await
            .unwrap();
        let second_sid = loop {
            match recv_timeout(&ev_rx, Duration::from_secs(20))
                .await
                .expect("timed out waiting for SessionCreated")
            {
                AgentEvent::SessionCreated {
                    session_id, cwd, ..
                } => {
                    eprintln!("[live-smoke] SessionCreated sid={session_id} cwd={cwd:?}");
                    break session_id;
                }
                AgentEvent::Error(err) => panic!("NewSession failed: {err}"),
                _ => {}
            }
        };
        assert_ne!(first_sid, second_sid);

        req_tx
            .send(AgentRequest::ListSessions {
                filter_cwd: false,
                cursor: None,
                show_archived: false,
            })
            .await
            .unwrap();
        let listed = loop {
            match recv_timeout(&ev_rx, Duration::from_secs(15))
                .await
                .expect("timed out waiting for SessionsListed")
            {
                AgentEvent::SessionsListed { sessions, .. } => break sessions,
                AgentEvent::Error(err) => panic!("ListSessions failed: {err}"),
                _ => {}
            }
        };
        eprintln!("[live-smoke] SessionsListed count={}", listed.len());
        for s in &listed {
            eprintln!(
                "  - sid={} cwd={} extra_dirs={} title={:?}",
                s.session_id,
                s.cwd.display(),
                s.additional_directories.len(),
                s.title
            );
        }

        // 4. Optional capability-gated checks
        if caps.can_set_title {
            req_tx
                .send(AgentRequest::SetSessionTitle {
                    session_id: first_sid.clone(),
                    title: "Smoke Renamed Title".into(),
                })
                .await
                .unwrap();
        }
        if caps.can_llm_providers {
            req_tx.send(AgentRequest::ListProviders).await.unwrap();
            if let Some(AgentEvent::ProvidersListed(providers)) =
                recv_timeout(&ev_rx, Duration::from_secs(5)).await
            {
                eprintln!("[live-smoke] ProvidersListed count={}", providers.len());
            }
        }

        // 5. Clean Disconnect
        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let disconnected = loop {
            match recv_timeout(&ev_rx, Duration::from_secs(10)).await {
                Some(AgentEvent::Disconnected { .. }) => break true,
                Some(_) => {}
                None => break false,
            }
        };
        assert!(disconnected, "expected clean Disconnected event");
        drop(req_tx);
        let _ = smol::future::or(
            async {
                worker.await;
            },
            async {
                smol::Timer::after(Duration::from_secs(5)).await;
            },
        )
        .await;
    });

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[cfg(feature = "remote")]
#[test]
fn test_end_to_end_remote_acp_over_real_websocket_and_streamable_http_with_bearer_auth() {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use agent_client_protocol::v2::schema::{
        AgentCapabilities, ContentChunk, IdleStateUpdate, InitializeResponse, MessageId,
        NewSessionResponse, PromptRequest, PromptResponse, SessionCapabilities, StateUpdate,
    };
    use agent_client_protocol::{Agent, on_receive_request};
    use agent_client_protocol_http::AcpHttpServer;
    use axum::http::StatusCode;
    use axum::middleware::{self, Next};
    use axum::response::IntoResponse;

    use crate::services::agent::AgentLaunchTarget;

    const EXPECTED_TOKEN: &str = "remote-test-token";
    const EXPECTED_WORKSPACE: &str = "core";

    // Build an in-process ACP v2 mock agent served by real AcpHttpServer (both HTTP/SSE & WebSocket).
    fn make_mock_v2_agent() -> impl ConnectTo<Client> {
        Agent
            .v2()
            .on_receive_request(
                async |init: InitializeRequest, responder, _cx| {
                    responder.respond(
                        InitializeResponse::new(
                            init.protocol_version,
                            Implementation::new("RemoteMockAgent", "1.0.0"),
                        )
                        .capabilities(AgentCapabilities::new().session(SessionCapabilities::new())),
                    )
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async |_req: NewSessionRequest, responder, _cx| {
                    responder.respond(NewSessionResponse::new(SessionId::new("remote-sess-1")))
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async |req: PromptRequest, responder: Responder<PromptResponse>, cx| {
                    let text_in = req
                        .prompt
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    let reply = format!("Echo from remote: {text_in}");
                    responder.respond(PromptResponse::new(MessageId::new("u-remote-1")))?;
                    let _ = cx.send_notification(UpdateSessionNotification::new(
                        req.session_id.clone(),
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            ContentBlock::Text(TextContent::new(reply)),
                            MessageId::new("msg-remote-1"),
                        )),
                    ));
                    let _ = cx.send_notification(UpdateSessionNotification::new(
                        req.session_id,
                        SessionUpdate::StateUpdate(StateUpdate::Idle(
                            IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                        )),
                    ));
                    Ok(())
                },
                on_receive_request!(),
            )
    }

    async fn check_auth_middleware(
        req: axum::extract::Request,
        next: Next,
    ) -> axum::response::Response {
        let auth_ok = req
            .headers()
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some(&format!("Bearer {EXPECTED_TOKEN}"));
        let ws_ok = req
            .headers()
            .get("x-workspace")
            .and_then(|v| v.to_str().ok())
            == Some(EXPECTED_WORKSPACE);
        if !auth_ok || !ws_ok {
            return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        }
        next.run(req).await
    }

    let server_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build server tokio runtime");

    let (port, shutdown_tx) = server_rt.block_on(async {
        let app = AcpHttpServer::new(make_mock_v2_agent)
            .into_router()
            .layer(middleware::from_fn(check_auth_middleware));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        (port, tx)
    });

    let mut custom_headers = BTreeMap::new();
    custom_headers.insert("X-Workspace".to_string(), EXPECTED_WORKSPACE.to_string());

    async fn recv_timeout(
        ev_rx: &async_channel::Receiver<AgentEvent>,
        timeout: Duration,
    ) -> Option<AgentEvent> {
        smol::future::or(async { ev_rx.recv().await.ok() }, async {
            smol::Timer::after(timeout).await;
            None
        })
        .await
    }

    // 1. Test both WebSocket (bare origin -> auto /acp) and Streamable HTTP/SSE (explicit /acp)
    for (label, url) in [
        ("websocket", format!("ws://127.0.0.1:{port}")),
        ("http-sse", format!("http://127.0.0.1:{port}/acp")),
    ] {
        let headers = custom_headers.clone();
        smol::block_on(async move {
            let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
            let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
            let worker = smol::spawn(run_acp_worker(req_rx, ev_tx));

            req_tx
                .send(AgentRequest::Connect {
                    target: AgentLaunchTarget::Remote {
                        name: format!("Remote {label}"),
                        url,
                        bearer_token: Some(EXPECTED_TOKEN.to_string()),
                        headers,
                    },
                    cwd: std::env::temp_dir(),
                    setup: SessionSetupOptions::default(),
                })
                .await
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            let sid = loop {
                let rem = deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or_else(|| panic!("timed out connecting over {label}"));
                match recv_timeout(&ev_rx, rem).await {
                    Some(AgentEvent::Connected {
                        agent_name,
                        session_id,
                        ..
                    }) => {
                        assert_eq!(agent_name, "RemoteMockAgent");
                        break session_id;
                    }
                    Some(AgentEvent::Error(err)) => {
                        panic!("unexpected error connecting over {label}: {err}");
                    }
                    Some(_) => {}
                    None => panic!("worker exited before Connected over {label}"),
                }
            };

            req_tx
                .send(AgentRequest::Prompt {
                    session_id: Some(sid),
                    content: format!("ping-{label}"),
                    files: vec![],
                    skills: vec![],
                })
                .await
                .unwrap();

            let prompt_deadline = Instant::now() + Duration::from_secs(10);
            let mut got_echo = false;
            let mut got_idle = false;
            while Instant::now() < prompt_deadline {
                let rem = prompt_deadline.saturating_duration_since(Instant::now());
                let Some(ev) = recv_timeout(&ev_rx, rem).await else {
                    break;
                };
                let inner = match &ev {
                    AgentEvent::SessionEvent { event, .. } => event.as_ref(),
                    other => other,
                };
                match inner {
                    AgentEvent::AgentMessageChunk { text, .. }
                        if text.contains(&format!("Echo from remote: ping-{label}")) =>
                    {
                        got_echo = true;
                    }
                    AgentEvent::AgentMessagePatch {
                        content: FieldPatch::Set(t),
                        ..
                    } if t.contains(&format!("Echo from remote: ping-{label}")) => {
                        got_echo = true;
                    }
                    AgentEvent::SessionState(SessionActivity::Idle { .. }) if got_echo => {
                        got_idle = true;
                        break;
                    }
                    AgentEvent::Error(err) => panic!("prompt error over {label}: {err}"),
                    _ => {}
                }
            }
            assert!(got_echo, "expected echoed reply over {label}");
            assert!(got_idle, "expected Idle after prompt over {label}");

            req_tx.send(AgentRequest::Disconnect).await.unwrap();
            let _ = recv_timeout(&ev_rx, Duration::from_secs(3)).await;
            drop(req_tx);
            let _ = smol::future::or(worker, async {
                smol::Timer::after(Duration::from_secs(3)).await;
            })
            .await;
        });
    }

    // 2. Wrong bearer token surfaces clean Error + Disconnected without hanging
    smol::block_on(async move {
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let worker = smol::spawn(run_acp_worker(req_rx, ev_tx));

        req_tx
            .send(AgentRequest::Connect {
                target: AgentLaunchTarget::Remote {
                    name: "Unauthorized WS".into(),
                    url: format!("ws://127.0.0.1:{port}"),
                    bearer_token: Some("wrong-token".into()),
                    headers: BTreeMap::new(),
                },
                cwd: std::env::temp_dir(),
                setup: SessionSetupOptions::default(),
            })
            .await
            .unwrap();

        let mut saw_error = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match recv_timeout(&ev_rx, rem).await {
                Some(AgentEvent::Error(_)) => {
                    saw_error = true;
                    break;
                }
                Some(AgentEvent::Disconnected { reason: Some(_) }) => {
                    saw_error = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(
            saw_error,
            "expected auth rejection error for bad bearer token"
        );

        drop(req_tx);
        let _ = smol::future::or(worker, async {
            smol::Timer::after(Duration::from_secs(3)).await;
        })
        .await;
    });

    let _ = shutdown_tx.send(());
    server_rt.shutdown_timeout(Duration::from_secs(2));
}

/// Live end-to-end smoke test verifying our `RemoteAcpTransport` (`agent-client-protocol-http`)
/// against a real `agentpool serve-acp --transport websocket` AND `--transport http` server
/// with `--token` Bearer authentication.
///
/// Run manually with:
/// `cargo test live_smoke_real_agentpool_serve_acp_remote_ws_and_http -- --ignored --nocapture`
#[cfg(feature = "remote")]
#[test]
#[ignore = "requires `agentpool` CLI installed on PATH"]
fn live_smoke_real_agentpool_serve_acp_remote_ws_and_http() {
    use std::net::TcpListener;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use crate::services::agent::AgentLaunchTarget;

    let base_dir = std::env::temp_dir().join(format!(
        "agentpool-rs-live-remote-smoke-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    let ws_dir = base_dir.join("workspace");
    std::fs::create_dir_all(&ws_dir).unwrap();

    let cfg_path = base_dir.join("smoke_agent.yml");
    std::fs::write(
        &cfg_path,
        "storage:\n  providers:\n    - type: memory\nagents:\n  smoke_agent:\n    type: native\n    model: test\n",
    )
    .unwrap();

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.local_addr().unwrap().port()
    }

    fn wait_for_tcp(port: u16, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("timed out waiting for agentpool server on 127.0.0.1:{port}");
    }

    for (transport, scheme, token) in [
        ("websocket", "ws", "ws-smoke-token"),
        ("http", "http", "http-smoke-token"),
    ] {
        let port = free_port();
        let child = Command::new("agentpool")
            .args([
                "serve-acp",
                &cfg_path.display().to_string(),
                "--agent",
                "smoke_agent",
                "--transport",
                transport,
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--token",
                token,
                "--max-protocol",
                "2",
                "--no-skills",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn agentpool serve-acp remote server");
        let _guard = KillOnDrop(child);

        wait_for_tcp(port, Duration::from_secs(20));

        let url = format!("{scheme}://127.0.0.1:{port}");
        eprintln!("[live-remote] Testing {transport} at {url}");

        let ws_clone = ws_dir.clone();
        smol::block_on(async move {
            let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
            let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
            let worker = smol::spawn(run_acp_worker(req_rx, ev_tx));

            req_tx
                .send(AgentRequest::Connect {
                    target: AgentLaunchTarget::Remote {
                        name: format!("Remote {transport}"),
                        url: url.clone(),
                        bearer_token: Some(token.to_string()),
                        headers: std::collections::BTreeMap::new(),
                    },
                    cwd: ws_clone,
                    setup: SessionSetupOptions::default(),
                })
                .await
                .unwrap();

            async fn recv_timeout(
                ev_rx: &async_channel::Receiver<AgentEvent>,
                timeout: Duration,
            ) -> Option<AgentEvent> {
                smol::future::or(async { ev_rx.recv().await.ok() }, async {
                    smol::Timer::after(timeout).await;
                    None
                })
                .await
            }

            let deadline = Instant::now() + Duration::from_secs(20);
            let sid = loop {
                let rem = deadline
                    .checked_duration_since(Instant::now())
                    .unwrap_or_else(|| panic!("timed out connecting via {transport}"));
                match recv_timeout(&ev_rx, rem).await {
                    Some(AgentEvent::Connected {
                        agent_name,
                        session_id,
                        ..
                    }) => {
                        eprintln!(
                            "[live-remote] {transport} Connected: {agent_name} sid={session_id}"
                        );
                        break session_id;
                    }
                    Some(AgentEvent::Error(err)) => {
                        panic!("remote {transport} error during connect: {err}");
                    }
                    Some(AgentEvent::Disconnected { reason }) => {
                        panic!("remote {transport} disconnected during connect: {reason:?}");
                    }
                    Some(_) => {}
                    None => panic!("worker exited before Connected on {transport}"),
                }
            };

            req_tx
                .send(AgentRequest::Prompt {
                    session_id: Some(sid),
                    content: format!("Hello over {transport}!"),
                    files: vec![],
                    skills: vec![],
                })
                .await
                .unwrap();

            let prompt_deadline = Instant::now() + Duration::from_secs(20);
            let mut saw_output = false;
            let mut saw_idle = false;
            while Instant::now() < prompt_deadline {
                let rem = prompt_deadline.saturating_duration_since(Instant::now());
                let Some(ev) = recv_timeout(&ev_rx, rem).await else {
                    break;
                };
                let inner = match &ev {
                    AgentEvent::SessionEvent { event, .. } => event.as_ref(),
                    other => other,
                };
                match inner {
                    AgentEvent::AgentMessageChunk { text, .. } if !text.is_empty() => {
                        saw_output = true;
                    }
                    AgentEvent::AgentMessagePatch {
                        content: FieldPatch::Set(t),
                        ..
                    } if !t.is_empty() => {
                        saw_output = true;
                    }
                    AgentEvent::SessionState(SessionActivity::Idle { .. }) if saw_output => {
                        saw_idle = true;
                        break;
                    }
                    AgentEvent::Error(err) => panic!("remote {transport} prompt error: {err}"),
                    _ => {}
                }
            }
            assert!(saw_output, "expected assistant output over {transport}");
            assert!(saw_idle, "expected Idle after prompt over {transport}");

            req_tx.send(AgentRequest::Disconnect).await.unwrap();
            let _ = recv_timeout(&ev_rx, Duration::from_secs(5)).await;
            drop(req_tx);
            let _ = smol::future::or(worker, async {
                smol::Timer::after(Duration::from_secs(3)).await;
            })
            .await;
        });
    }

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[test]
fn test_convert_workspace_mcp_prefers_acp_in_process_and_falls_back_to_http() {
    use crate::services::agent::messages::WorkspaceMcpTarget;
    use crate::services::workspace_mcp::{WORKSPACE_MCP_SERVER_NAME, WorkspaceMcpServer};

    let (workspace_srv, _action_rx) = WorkspaceMcpServer::new();
    let bridge = McpAcpBridge::with_workspace_mcp(Some(workspace_srv));
    let target = WorkspaceMcpTarget {
        http_url: Some("http://127.0.0.1:4242/mcp".into()),
        http_bearer_token: Some("secret-tok".into()),
    };

    // 1. Agent advertises BOTH ACP and HTTP -> prefers in-process MCP-over-ACP
    let caps_acp = SessionCapabilitiesInfo {
        can_mcp_acp: true,
        can_mcp_http: true,
        ..Default::default()
    };
    let servers =
        convert::convert_mcp_servers_with_workspace(&[], Some(&target), &caps_acp, &bridge);
    assert_eq!(servers.len(), 1);
    let server_id = match &servers[0] {
        McpServer::Acp(acp) => {
            assert_eq!(acp.name, WORKSPACE_MCP_SERVER_NAME);
            acp.server_id.clone()
        }
        other => panic!("expected McpServer::Acp, got {other:?}"),
    };

    // Calling mcp/message on the bridge directly dispatches to the in-process WorkspaceMcpServer
    let list_resp = smol::block_on(bridge.handle_request(MessageMcpRequest::new(
        server_id,
        "req-1",
        "tools/list",
    )))
    .expect("in-process tools/list succeeds");
    match list_resp {
        MessageMcpResponse::Result { result, .. } => {
            assert!(result["tools"].as_array().is_some_and(|t| t.len() == 7));
        }
        other => panic!("expected Result, got {other:?}"),
    }

    // 2. Agent advertises HTTP only -> falls back to loopback HTTP with Bearer header
    let caps_http = SessionCapabilitiesInfo {
        can_mcp_acp: false,
        can_mcp_http: true,
        ..Default::default()
    };
    let servers_http =
        convert::convert_mcp_servers_with_workspace(&[], Some(&target), &caps_http, &bridge);
    assert_eq!(servers_http.len(), 1);
    match &servers_http[0] {
        McpServer::Http(http) => {
            assert_eq!(http.name, WORKSPACE_MCP_SERVER_NAME);
            assert_eq!(http.url, "http://127.0.0.1:4242/mcp");
            assert!(
                http.headers
                    .iter()
                    .any(|h| h.name == "Authorization" && h.value == "Bearer secret-tok")
            );
        }
        other => panic!("expected McpServer::Http, got {other:?}"),
    }
}

/// A `NewSession` tagged with a `delegation_id` (workspace MCP stripped for `ask_agent`)
/// echoes the tag on `SessionCreated` and does not replace the connection's default setup:
/// the replacement session opened after deleting the last one still uses the user's setup.
#[test]
fn test_delegated_new_session_is_tagged_and_keeps_default_setup() {
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, DeleteSessionRequest,
        DeleteSessionResponse, InitializeResponse, ListSessionsResponse, NewSessionResponse,
        SessionCapabilities, SessionDeleteCapabilities, SessionId, SessionSystemPromptCapabilities,
    };

    fn prompt_text(req: &NewSessionRequest) -> Option<String> {
        let prompt = req.system_prompt.as_ref()?;
        serde_json::to_value(prompt).ok().map(|v| v.to_string())
    }

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let next_sid = Arc::new(AtomicU64::new(1));
        let prompts: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let next_sid_cb = next_sid.clone();
        let prompts_cb = prompts.clone();

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-delegation-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new().session(
                            SessionCapabilities::new()
                                .system_prompt(SessionSystemPromptCapabilities::new())
                                .delete(SessionDeleteCapabilities::new()),
                        );
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-delegation-agent", "1.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        prompts_cb.lock().unwrap().push(prompt_text(&req));
                        let n = next_sid_cb.fetch_add(1, Ordering::Relaxed);
                        responder.respond(NewSessionResponse::new(SessionId::new(format!("s-{n}"))))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: DeleteSessionRequest,
                                responder: Responder<DeleteSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(DeleteSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let user_setup = SessionSetupOptions {
            system_prompt: Some("user prompt".into()),
            ..Default::default()
        };
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let cwd = std::env::current_dir().unwrap();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-delegation-agent",
                vec![],
                cwd,
                user_setup,
                &req_rx,
                &ev_tx,
            )
            .await
        });

        loop {
            if let AgentEvent::Connected { .. } = ev_rx.recv().await.unwrap() {
                break;
            }
        }

        // Delegated session with a different (stripped) setup, tagged with its delegation.
        req_tx
            .send(AgentRequest::NewSession {
                cwd: None,
                setup: SessionSetupOptions {
                    system_prompt: Some("delegated prompt".into()),
                    ..Default::default()
                },
                delegation_id: Some(7),
            })
            .await
            .unwrap();
        loop {
            if let AgentEvent::SessionCreated {
                session_id,
                delegation_id,
                ..
            } = ev_rx.recv().await.unwrap()
            {
                assert_eq!(session_id, "s-2");
                assert_eq!(delegation_id, Some(7), "SessionCreated must echo the tag");
                break;
            }
        }

        // Remove both sessions: the worker opens a replacement with its default setup.
        req_tx
            .send(AgentRequest::CloseSession {
                session_id: "s-2".into(),
            })
            .await
            .unwrap();
        req_tx
            .send(AgentRequest::DeleteSession {
                session_id: "s-1".into(),
            })
            .await
            .unwrap();
        loop {
            if let AgentEvent::SessionCreated { delegation_id, .. } = ev_rx.recv().await.unwrap() {
                assert_eq!(delegation_id, None);
                break;
            }
        }

        let prompts = prompts.lock().unwrap().clone();
        assert_eq!(
            prompts.len(),
            3,
            "initial, delegated, replacement: {prompts:?}"
        );
        assert!(
            prompts[1]
                .as_deref()
                .is_some_and(|p| p.contains("delegated prompt"))
        );
        assert!(
            prompts[2]
                .as_deref()
                .is_some_and(|p| p.contains("user prompt")),
            "replacement session must use the user's setup, not the delegated one: {prompts:?}"
        );

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

async fn recv_event_timeout(
    ev_rx: &async_channel::Receiver<AgentEvent>,
    timeout: std::time::Duration,
) -> Option<AgentEvent> {
    smol::future::or(async { ev_rx.recv().await.ok() }, async {
        smol::Timer::after(timeout).await;
        None
    })
    .await
}

/// Connect to `command` and collect its stderr lines and the reported failure.
#[cfg(unix)]
async fn launch_failing_agent(command: &str) -> (Vec<String>, Option<String>) {
    use std::time::{Duration, Instant};

    let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
    let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
    let worker = smol::spawn(run_acp_worker(req_rx, ev_tx));
    req_tx
        .send(AgentRequest::Connect {
            target: AgentLaunchTarget::CommandLine(command.into()),
            cwd: std::env::temp_dir(),
            setup: SessionSetupOptions::default(),
        })
        .await
        .unwrap();

    let mut stderr_lines = Vec::new();
    let mut failure = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && failure.is_none() {
        let rem = deadline.saturating_duration_since(Instant::now());
        match recv_event_timeout(&ev_rx, rem).await {
            Some(AgentEvent::AgentStderr(line)) => stderr_lines.push(line),
            Some(AgentEvent::Disconnected {
                reason: Some(reason),
            }) => failure = Some(reason),
            Some(_) => {}
            None => break,
        }
    }
    drop(req_tx);
    let _ = smol::future::or(worker, async {
        smol::Timer::after(Duration::from_secs(3)).await;
    })
    .await;
    (stderr_lines, failure)
}

/// A local agent that fails during startup explains why: its stderr lines reach the UI as
/// `AgentStderr` events before the worker reports the failed connection.
#[cfg(unix)]
#[test]
fn test_agent_stderr_is_forwarded_before_a_failed_launch() {
    smol::block_on(async {
        let (stderr_lines, failure) = launch_failing_agent(
            "sh -c 'sleep 0.3; echo \"error: ANTHROPIC_API_KEY is not set\" >&2; exit 3'",
        )
        .await;
        assert!(failure.is_some(), "the failed launch must be reported");
        assert_eq!(
            stderr_lines,
            vec!["error: ANTHROPIC_API_KEY is not set".to_string()],
            "stderr must arrive before the failure is reported"
        );
    });
}

/// An agent that exits immediately (e.g. rejecting an unknown flag) races the handshake:
/// either the SDK sees the exit and reports it with the agent's stderr, or our first write
/// fails and the SDK drops stderr, reporting only a broken pipe. Either way the failure must
/// explain itself: through the agent's own message, or by naming the command to run by hand.
#[cfg(unix)]
#[test]
fn test_agent_exiting_immediately_gets_an_explained_failure() {
    smol::block_on(async {
        let (stderr, failure) =
            launch_failing_agent("sh -c 'echo \"unknown flag\" >&2; exit 2'").await;
        let failure = failure.expect("the failed launch must be reported");
        let shows_stderr =
            failure.contains("unknown flag") || stderr.iter().any(|l| l == "unknown flag");
        let names_command = failure.contains("Run `sh -c");
        assert!(
            shows_stderr || names_command,
            "unexplained failure: {failure}"
        );
        assert!(
            !failure.contains("Broken pipe") || names_command,
            "a bare broken pipe must come with the hint: {failure}"
        );
    });
}

#[test]
fn explain_agent_exit_turns_a_bare_broken_pipe_into_a_hint() {
    let err = explain_agent_exit(
        anyhow::anyhow!("Internal error: \"Broken pipe (os error 32)\""),
        "my-agent --stdio",
    );
    let text = format!("{err:#}");
    assert!(
        text.contains("Run `my-agent --stdio` in a terminal"),
        "{text}"
    );
    assert!(
        text.contains("Broken pipe"),
        "keeps the original detail: {text}"
    );

    let other = explain_agent_exit(anyhow::anyhow!("connection refused"), "my-agent");
    assert_eq!(format!("{other:#}"), "connection refused");
}

#[test]
fn test_convert_elicitation_constraints() {
    use agent_client_protocol::v2::schema::{
        ElicitationFormMode, ElicitationSchema, ElicitationScope, ElicitationSessionScope,
        SessionId,
    };

    let expected = serde_json::json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "minLength": 2, "maxLength": 40 },
            "email": { "type": "string", "format": "email" },
            "host": { "type": "string", "format": "hostname" },
            "replicas": { "type": "integer", "minimum": 1, "maximum": 5, "default": 2 },
            "ratio": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
            "regions": {
                "type": "array",
                "minItems": 1,
                "maxItems": 2,
                "items": { "type": "string", "enum": ["eu", "us", "ap"] }
            }
        }
    });
    let schema: ElicitationSchema =
        serde_json::from_value(expected.clone()).expect("schema parses");
    let req = CreateElicitationRequest::new(
        ElicitationMode::Form(ElicitationFormMode::new(
            ElicitationScope::Session(ElicitationSessionScope::new(SessionId::new("s1"))),
            schema,
        )),
        "Configure",
    );
    let ElicitationModeUi::Form { schema } =
        convert_elicitation_request(1, &req).expect("form").mode
    else {
        panic!("expected form mode");
    };
    assert_eq!(schema, expected);
}

#[test]
fn test_local_tools_ask_through_the_permission_overlay() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, IdleStateUpdate,
        Implementation, InitializeRequest, InitializeResponse, ListSessionsResponse,
        McpAcpCapabilities, McpCapabilities, MessageMcpNotification, MessageMcpRequest,
        MessageMcpResponse, NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse,
        SessionCapabilities, SessionId, SessionUpdate, StateUpdate, StopReason,
    };
    use agent_client_protocol::{Agent, Channel, Client};
    use serde_json::json;

    use agent_client_protocol::v2::schema::McpServerAcp;
    use serde_json::Value;

    use crate::services::local_tools_mcp::LOCAL_TOOLS_MCP_SERVER_NAME;

    let root = std::env::temp_dir().join(format!("agentpool-local-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();

    smol::block_on(async {
        let (client_transport, agent_transport) = Channel::duplex();
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

        let local_server: Arc<Mutex<Option<McpServerAcp>>> = Arc::new(Mutex::new(None));
        let results: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let local_server_cb = Arc::clone(&local_server);
        let local_server_prompt = Arc::clone(&local_server);
        let results_cb = Arc::clone(&results);
        let progress: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let progress_cb = Arc::clone(&progress);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-remote-agent")
                .on_receive_notification(
                    async move |n: MessageMcpNotification, _cx: ConnectionTo<Client>| {
                        progress_cb.lock().unwrap().push((
                            n.method.clone(),
                            Value::Object(n.params.clone().unwrap_or_default()),
                        ));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let caps = AgentCapabilities::new().session(
                            SessionCapabilities::new()
                                .mcp(McpCapabilities::new().acp(McpAcpCapabilities::new())),
                        );
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("RemoteAgent", "2.0.0"),
                            )
                            .capabilities(caps),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        *local_server_cb.lock().unwrap() =
                            req.mcp_servers.iter().find_map(|s| match s {
                                McpServer::Acp(a) if a.name == LOCAL_TOOLS_MCP_SERVER_NAME => {
                                    Some(a.clone())
                                }
                                _ => None,
                            });
                        responder.respond(NewSessionResponse::new(SessionId::new("s-local")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        responder.respond(PromptResponse::new("msg-local-1"))?;
                        let sid = req.session_id.clone();
                        let server_id = local_server_prompt
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|s| s.server_id.clone())
                            .expect("agentpool-local was offered");
                        let results_task = Arc::clone(&results_cb);
                        let cx_task = cx.clone();
                        cx.spawn(async move {
                            let calls = [
                                json!({ "name": "write_file", "arguments": { "path": "hello.txt", "content": "hi" }, "_meta": { "progressToken": "p-write" } }),
                                json!({ "name": "run_command", "arguments": { "command": "echo x > made.txt" } }),
                            ];
                            for (n, call) in calls.into_iter().enumerate() {
                                let resp = cx_task
                                    .send_request(
                                        MessageMcpRequest::new(
                                            server_id.clone(),
                                            format!("local-{n}"),
                                            "tools/call",
                                        )
                                        .params(call.as_object().unwrap().clone()),
                                    )
                                    .block_task()
                                    .await?;
                                if let MessageMcpResponse::Result { result, .. } = resp {
                                    results_task.lock().unwrap().push(result);
                                }
                            }
                            cx_task.send_notification(UpdateSessionNotification::new(
                                sid,
                                SessionUpdate::StateUpdate(StateUpdate::Idle(
                                    IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                                )),
                            ))?;
                            Ok(())
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let setup = SessionSetupOptions {
            local_tools: true,
            ..Default::default()
        };
        let client_root = root.clone();
        let client_task = smol::spawn(async move {
            run_connection_with_transport_and_bridge(
                client_transport,
                "mock-remote-agent",
                vec![],
                client_root,
                setup,
                McpAcpBridge::new(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        loop {
            if matches!(ev_rx.recv().await.unwrap(), AgentEvent::Connected { .. }) {
                break;
            }
        }
        assert!(
            local_server.lock().unwrap().is_some(),
            "session/new should offer agentpool-local over MCP-over-ACP"
        );

        req_tx
            .send(AgentRequest::Prompt {
                session_id: None,
                content: "write a file".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        // Allow the write, deny the command.
        let mut titles = Vec::new();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            if let AgentEvent::PermissionRequested(p) = unwrap_session_event(&ev) {
                titles.push(p.title.clone());
                let option = if titles.len() == 1 {
                    "agentpool-local:allow-once"
                } else {
                    "agentpool-local:deny"
                };
                assert!(p.options.iter().any(|o| o.option_id == option));
                req_tx
                    .send(AgentRequest::RespondPermission {
                        request_id: p.request_id,
                        decision: PermissionDecision::Selected(option.into()),
                    })
                    .await
                    .unwrap();
            }
            if matches!(
                unwrap_session_event(&ev),
                AgentEvent::SessionState(SessionActivity::Idle { .. })
            ) {
                break;
            }
        }

        assert_eq!(titles.len(), 2, "{titles:?}");
        assert!(titles[0].starts_with("Create "), "{titles:?}");
        assert_eq!(titles[1], "Run a command");
        let results = results.lock().unwrap().clone();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["isError"], false, "{}", results[0]);
        assert_eq!(results[1]["isError"], true, "{}", results[1]);
        assert_eq!(
            std::fs::read_to_string(root.join("hello.txt")).unwrap(),
            "hi"
        );
        assert!(!root.join("made.txt").exists());
        // The write passed a progress token: while it waited, the agent heard why.
        let progress = progress.lock().unwrap().clone();
        assert!(
            progress
                .iter()
                .any(|(method, params)| method == "notifications/progress"
                    && params["progressToken"] == "p-write"
                    && params["message"]
                        .as_str()
                        .is_some_and(|m| m.starts_with("Waiting for the user's approval"))),
            "{progress:?}"
        );
        // The command passed none: no progress for it.
        assert!(
            progress
                .iter()
                .all(|(_, params)| params["progressToken"] == "p-write")
        );

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_local_tools_notice_when_the_agent_lacks_mcp_over_acp() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, Implementation,
        InitializeRequest, InitializeResponse, ListSessionsResponse, NewSessionRequest,
        NewSessionResponse, SessionCapabilities, SessionId,
    };
    use agent_client_protocol::{Agent, Channel, Client};

    use crate::services::local_tools_mcp::LOCAL_TOOLS_MCP_SERVER_NAME;

    smol::block_on(async {
        let (client_transport, agent_transport) = Channel::duplex();
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let offered = Arc::new(Mutex::new(Vec::<String>::new()));
        let offered_cb = Arc::clone(&offered);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-agent-without-mcp-acp")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("PlainAgent", "2.0.0"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        offered_cb
                            .lock()
                            .unwrap()
                            .extend(req.mcp_servers.iter().map(|s| match s {
                                McpServer::Acp(a) => a.name.clone(),
                                other => format!("{other:?}"),
                            }));
                        responder.respond(NewSessionResponse::new(SessionId::new("s-plain")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let setup = SessionSetupOptions {
            local_tools: true,
            ..Default::default()
        };
        let client_task = smol::spawn(async move {
            run_connection_with_transport_and_bridge(
                client_transport,
                "mock-agent-without-mcp-acp",
                vec![],
                std::env::temp_dir(),
                setup,
                McpAcpBridge::new(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        loop {
            if matches!(ev_rx.recv().await.unwrap(), AgentEvent::Connected { .. }) {
                break;
            }
        }
        // A second new session must not repeat the notice.
        req_tx
            .send(AgentRequest::NewSession {
                cwd: None,
                setup: SessionSetupOptions::default(),
                delegation_id: None,
            })
            .await
            .unwrap();
        let mut notices = Vec::new();
        loop {
            let ev = ev_rx.recv().await.unwrap();
            if let AgentEvent::SessionEvent { session_id, event } = &ev
                && let AgentEvent::Notice(msg) = event.as_ref()
            {
                notices.push((session_id.clone(), msg.clone()));
            }
            if matches!(ev, AgentEvent::SessionCreated { .. }) {
                break;
            }
        }
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].0, "s-plain");
        assert!(notices[0].1.contains("MCP-over-ACP"), "{}", notices[0].1);
        assert!(
            !offered
                .lock()
                .unwrap()
                .iter()
                .any(|n| n == LOCAL_TOOLS_MCP_SERVER_NAME)
        );

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

/// A session that is not open in the worker (it failed to load, or was closed for a deletion
/// the agent then refused) must not stay open in the app, and a prompt to it is rejected for
/// that session instead of reporting the whole connection as signed out.
#[test]
fn test_sessions_the_worker_lost_are_closed_and_prompts_to_them_rejected() {
    use agent_client_protocol::Channel;
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, DeleteSessionRequest,
        DeleteSessionResponse, InitializeResponse, ListSessionsResponse, NewSessionResponse,
        ResumeSessionRequest, ResumeSessionResponse, SessionCapabilities,
        SessionDeleteCapabilities, SessionId,
    };

    smol::block_on(async {
        let (client_ch, agent_ch) = Channel::duplex();
        let agent_task = smol::spawn(async move {
            let refused = || agent_client_protocol::Error::internal_error().data("not now");
            let _ = Agent
                .v2()
                .name("mock-refusing-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("mock-refusing-agent", "1.0.0"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(
                                    SessionCapabilities::new()
                                        .delete(SessionDeleteCapabilities::new()),
                                ),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-new")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ResumeSessionRequest,
                                responder: Responder<ResumeSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond_with_error(refused())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: DeleteSessionRequest,
                                responder: Responder<DeleteSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond_with_error(refused())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-refusing-agent",
                Vec::new(),
                std::env::temp_dir(),
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });
        let wait_for = async |what: &str, wanted: &dyn Fn(&AgentEvent) -> bool| {
            loop {
                let ev = recv_event_timeout(&ev_rx, std::time::Duration::from_secs(20))
                    .await
                    .unwrap_or_else(|| panic!("no event: {what}"));
                assert!(!matches!(ev, AgentEvent::AuthRequired { .. }), "{what}");
                if wanted(&ev) {
                    break;
                }
            }
        };
        let closed = |id: &'static str| move |ev: &AgentEvent| matches!(ev, AgentEvent::SessionClosed { session_id } if session_id == id);
        wait_for("connected", &|ev| {
            matches!(ev, AgentEvent::Connected { .. })
        })
        .await;

        req_tx
            .send(AgentRequest::ResumeSession {
                session_id: "s-old".into(),
                cwd: std::env::temp_dir(),
                title: None,
                cursor: None,
                setup: SessionSetupOptions::default(),
            })
            .await
            .unwrap();
        wait_for("failed resume", &closed("s-old")).await;

        req_tx
            .send(AgentRequest::Prompt {
                session_id: Some("s-old".into()),
                content: "hi".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();
        wait_for("rejected prompt", &|ev| {
            matches!(ev, AgentEvent::SessionEvent { session_id, event } if session_id == "s-old"
                && matches!(&**event, AgentEvent::PromptRejected { fallback_content, raw_blocks, .. }
                    if fallback_content == "hi" && raw_blocks.len() == 1))
        })
        .await;

        req_tx
            .send(AgentRequest::PromptBlocks {
                session_id: Some("s-new".into()),
                fallback_content: String::new(),
                raw_blocks: vec![serde_json::json!(1)],
                idempotency_key: None,
            })
            .await
            .unwrap();
        wait_for("rejected blocks", &|ev| {
            matches!(ev, AgentEvent::SessionEvent { session_id, event } if session_id == "s-new"
                && matches!(&**event, AgentEvent::PromptRejected { .. }))
        })
        .await;

        req_tx
            .send(AgentRequest::DeleteSession {
                session_id: "s-new".into(),
            })
            .await
            .unwrap();
        wait_for("refused deletion", &closed("s-new")).await;

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn session_updates_sent_immediately_after_new_and_fork_responses_are_not_dropped() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, AvailableCommandsUpdate, Command, ForkSessionResponse,
        InitializeResponse, ListSessionsResponse, NewSessionResponse, RunningStateUpdate,
        SessionCapabilities, SessionForkCapabilities, SessionUpdate, UpdateSessionNotification,
    };

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let next_id = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let next_id_new = Arc::clone(&next_id);
        let next_id_fork = Arc::clone(&next_id);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("immediate-update-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("Immediate", "1"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(
                                    SessionCapabilities::new().fork(SessionForkCapabilities::new()),
                                ),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                cx: ConnectionTo<Client>| {
                        let n = next_id_new.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let sid = SessionId::new(format!("s-{n}"));
                        responder.respond(NewSessionResponse::new(sid.clone()))?;
                        // Send updates immediately behind the response with zero delay.
                        cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::StateUpdate(StateUpdate::Running(
                                RunningStateUpdate::new(),
                            )),
                        ))?;
                        cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
                                vec![AvailableCommand::Command(Command::new(
                                    format!("cmd-{n}"),
                                    "desc",
                                ))],
                            )),
                        ))?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ForkSessionRequest,
                                responder: Responder<ForkSessionResponse>,
                                cx: ConnectionTo<Client>| {
                        let n = next_id_fork.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let sid = SessionId::new(format!("fork-{n}"));
                        responder.respond(ForkSessionResponse::new(sid.clone()))?;
                        cx.send_notification(UpdateSessionNotification::new(
                            sid.clone(),
                            SessionUpdate::StateUpdate(StateUpdate::Running(
                                RunningStateUpdate::new(),
                            )),
                        ))?;
                        cx.send_notification(UpdateSessionNotification::new(
                            sid,
                            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
                                vec![AvailableCommand::Command(Command::new(
                                    format!("cmd-{n}"),
                                    "desc",
                                ))],
                            )),
                        ))?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_transport,
                "immediate",
                Vec::new(),
                std::env::temp_dir(),
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        async fn expect_session_and_immediate_updates(
            ev_rx: &Receiver<AgentEvent>,
            expected_sid: &str,
            expected_cmd: &str,
            expect_connected: bool,
        ) {
            let mut saw_created = false;
            let mut saw_running = false;
            let mut saw_cmd = false;
            let deadline = smol::Timer::after(Duration::from_secs(3));
            futures_util::pin_mut!(deadline);
            while !(saw_created && saw_running && saw_cmd) {
                let next = smol::future::race(async { Some(ev_rx.recv().await.ok()) }, async {
                    (&mut deadline).await;
                    None
                })
                .await;
                let Some(Some(ev)) = next else {
                    panic!(
                        "timed out waiting for immediate updates on {expected_sid}: \
                         created={saw_created}, running={saw_running}, cmd={saw_cmd}"
                    );
                };
                match ev {
                    AgentEvent::Connected { session_id, .. }
                        if expect_connected && session_id == expected_sid =>
                    {
                        assert!(
                            !saw_running && !saw_cmd,
                            "updates arrived before Connected for {expected_sid}"
                        );
                        saw_created = true;
                    }
                    AgentEvent::SessionCreated { session_id, .. }
                        if !expect_connected && session_id == expected_sid =>
                    {
                        assert!(
                            !saw_running && !saw_cmd,
                            "updates arrived before SessionCreated for {expected_sid}"
                        );
                        saw_created = true;
                    }
                    AgentEvent::SessionEvent { session_id, event }
                        if session_id == expected_sid =>
                    {
                        match *event {
                            AgentEvent::SessionState(SessionActivity::Running) => {
                                saw_running = true;
                            }
                            AgentEvent::AvailableCommandsUpdated(cmds)
                                if cmds.iter().any(|c| c.name == expected_cmd) =>
                            {
                                saw_cmd = true;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }

        // 1. Initial session on connect
        expect_session_and_immediate_updates(&ev_rx, "s-1", "cmd-1", true).await;

        // 2. Explicit NewSession
        req_tx
            .send(AgentRequest::NewSession {
                cwd: None,
                setup: SessionSetupOptions::default(),
                delegation_id: None,
            })
            .await
            .unwrap();
        expect_session_and_immediate_updates(&ev_rx, "s-2", "cmd-2", false).await;

        // 3. ForkSession
        req_tx
            .send(AgentRequest::ForkSession {
                session_id: "s-1".into(),
                cwd: None,
                cursor_id: None,
                setup: SessionSetupOptions::default(),
            })
            .await
            .unwrap();
        expect_session_and_immediate_updates(&ev_rx, "fork-3", "cmd-3", false).await;

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn hung_initialize_can_be_cancelled_by_disconnect_or_reconnect_or_channel_close() {
    use agent_client_protocol::v2::schema::InitializeResponse;

    smol::block_on(async {
        for mode in ["disconnect", "reconnect", "shutdown"] {
            let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
            let agent_task = smol::spawn(async move {
                let _ = Agent
                    .v2()
                    .name("hung-init-agent")
                    .on_receive_request(
                        async move |_req: InitializeRequest,
                                    _responder: Responder<InitializeResponse>,
                                    _cx: ConnectionTo<Client>| {
                            // Never answer initialize.
                            smol::future::pending::<Result<(), agent_client_protocol::Error>>()
                                .await
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .connect_to(agent_transport)
                    .await;
            });

            let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
            let (ev_tx, _ev_rx) = async_channel::unbounded::<AgentEvent>();
            let client_task = smol::spawn(async move {
                run_connection_with_transport(
                    client_transport,
                    "hung-init",
                    Vec::new(),
                    std::env::temp_dir(),
                    SessionSetupOptions::default(),
                    &req_rx,
                    &ev_tx,
                )
                .await
            });

            smol::Timer::after(Duration::from_millis(30)).await;
            match mode {
                "disconnect" => {
                    req_tx.send(AgentRequest::Disconnect).await.unwrap();
                }
                "reconnect" => {
                    req_tx
                        .send(AgentRequest::Connect {
                            target: AgentLaunchTarget::CommandLine("other".into()),
                            cwd: std::env::temp_dir(),
                            setup: SessionSetupOptions::default(),
                        })
                        .await
                        .unwrap();
                }
                "shutdown" => {
                    drop(req_tx);
                }
                _ => unreachable!(),
            }

            let finished = smol::future::race(async { Some(client_task.await) }, async {
                smol::Timer::after(Duration::from_secs(2)).await;
                None
            })
            .await;

            let outcome = finished
                .unwrap_or_else(|| panic!("hung initialize was not cancelled on `{mode}`"))
                .expect("cancelled initialize should exit cleanly");
            match mode {
                "disconnect" => assert!(matches!(outcome, ConnectionExit::Disconnected)),
                "reconnect" => assert!(matches!(outcome, ConnectionExit::Reconnect { .. })),
                "shutdown" => assert!(matches!(outcome, ConnectionExit::Shutdown)),
                _ => unreachable!(),
            }
            drop(agent_task);
        }
    });
}

#[test]
fn hung_initialize_times_out_with_actionable_error() {
    use agent_client_protocol::v2::schema::InitializeResponse;

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("slow-init-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                _responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        smol::future::pending::<Result<(), agent_client_protocol::Error>>().await
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let (_req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, _ev_rx) = async_channel::unbounded::<AgentEvent>();
        let err = run_connection_with_transport_and_bridge_with_options(
            client_transport,
            "slow-agent",
            Vec::new(),
            std::env::temp_dir(),
            SessionSetupOptions::default(),
            McpAcpBridge::new(),
            &req_rx,
            &ev_tx,
            Duration::from_millis(120),
            VecDeque::new(),
        )
        .await
        .err()
        .expect("hung initialize should time out");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Timed out") && msg.contains("initialize"),
            "unexpected timeout error: {msg}"
        );
        drop(agent_task);
    });
}

#[test]
fn non_lifecycle_requests_during_initialize_are_replayed_after_handshake() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, InitializeResponse, ListSessionsResponse, NewSessionResponse,
        SessionCapabilities, SessionInfo,
    };

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let (release_tx, release_rx) = async_channel::bounded::<()>(1);
        let list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let list_calls_cb = Arc::clone(&list_calls);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("delayed-init-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        let _ = release_rx.recv().await;
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("Delayed", "1"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-1")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        let n = list_calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        responder.respond(ListSessionsResponse::new(vec![SessionInfo::new(
                            SessionId::new(format!("listed-{n}")),
                            std::env::temp_dir(),
                        )]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_transport,
                "delayed",
                Vec::new(),
                std::env::temp_dir(),
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        // Queue a non-lifecycle request while initialize is still pending.
        req_tx
            .send(AgentRequest::ListSessions {
                filter_cwd: false,
                cursor: None,
                show_archived: false,
            })
            .await
            .unwrap();
        smol::Timer::after(Duration::from_millis(30)).await;
        release_tx.send(()).await.unwrap();

        let mut listed_count = 0usize;
        let deadline = smol::Timer::after(Duration::from_secs(3));
        futures_util::pin_mut!(deadline);
        while listed_count < 2 {
            let next = smol::future::race(async { Some(ev_rx.recv().await.ok()) }, async {
                (&mut deadline).await;
                None
            })
            .await;
            let Some(Some(ev)) = next else {
                panic!(
                    "expected both buffered and post-connect ListSessions responses, got {listed_count}"
                );
            };
            if matches!(ev, AgentEvent::SessionsListed { .. }) {
                listed_count += 1;
            }
        }
        assert!(
            list_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "buffered ListSessions request was dropped during initialize"
        );

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[cfg(unix)]
#[test]
fn hung_subprocess_is_terminated_when_cancelled_during_initialize() {
    smol::block_on(async {
        let pid_file = std::env::temp_dir().join(format!(
            "agentpool-hung-init-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let script = format!("echo $$ > '{}'; exec sleep 60", pid_file.display());
        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let worker_task = smol::spawn(run_acp_worker(req_rx, ev_tx));

        req_tx
            .send(AgentRequest::Connect {
                target: AgentLaunchTarget::Profile {
                    name: "hung".into(),
                    command: "sh".into(),
                    args: vec!["-c".into(), script],
                    env: Default::default(),
                },
                cwd: std::env::temp_dir(),
                setup: SessionSetupOptions::default(),
            })
            .await
            .unwrap();

        // Wait for the child to write its PID.
        let mut child_pid: Option<u32> = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                child_pid = Some(pid);
                break;
            }
            smol::Timer::after(Duration::from_millis(20)).await;
        }
        let pid = child_pid.expect("child process should have started and written its PID");

        // Cancel with Disconnect while initialize is still hanging.
        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let disconnected = smol::future::race(
            async {
                loop {
                    match ev_rx.recv().await {
                        Ok(AgentEvent::Disconnected { .. }) => return true,
                        Ok(_) => {}
                        Err(_) => return false,
                    }
                }
            },
            async {
                smol::Timer::after(Duration::from_secs(3)).await;
                false
            },
        )
        .await;
        assert!(
            disconnected,
            "worker did not emit Disconnected after cancelling hung initialize"
        );

        // Verify the child process was terminated (wait briefly for OS reaping).
        let mut dead = false;
        for _ in 0..50 {
            let status = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status();
            if status.is_ok_and(|s| !s.success()) {
                dead = true;
                break;
            }
            smol::Timer::after(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_file(&pid_file);
        if !dead {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
            panic!("child process {pid} was still alive after cancelling hung initialize");
        }

        drop(req_tx);
        let _ = smol::future::race(
            async {
                worker_task.await;
                true
            },
            async {
                smol::Timer::after(Duration::from_secs(2)).await;
                false
            },
        )
        .await;
    });
}

#[test]
fn clean_peer_exit_emits_disconnected_promptly() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, InitializeResponse, ListSessionsResponse, NewSessionResponse,
        SessionCapabilities,
    };

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let (close_tx, close_rx) = async_channel::bounded::<()>(1);

        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("clean-exit-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("CleanExit", "1"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-1")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(
                    agent_transport,
                    move |_cx: ConnectionTo<Client>| async move {
                        let _ = close_rx.recv().await;
                        // Return Ok(()) cleanly (simulating an agent exiting with status 0).
                        Ok(())
                    },
                )
                .await;
        });

        let (_req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_transport,
                "clean-exit",
                Vec::new(),
                std::env::temp_dir(),
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        // Wait until connected.
        loop {
            if matches!(ev_rx.recv().await.unwrap(), AgentEvent::Connected { .. }) {
                break;
            }
        }

        // Trigger a clean exit on the agent side.
        close_tx.send(()).await.unwrap();
        let _ = agent_task.await;

        let exit = smol::future::race(async { Some(client_task.await) }, async {
            smol::Timer::after(Duration::from_secs(2)).await;
            None
        })
        .await;
        let outcome = exit
            .expect("client worker hung after peer exited cleanly")
            .expect("clean exit should return ConnectionExit::Disconnected");
        assert!(matches!(outcome, ConnectionExit::Disconnected));
    });
}

#[test]
fn prompt_to_unknown_session_emits_prompt_rejected_not_auth_required() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, InitializeResponse, ListSessionsResponse, NewSessionResponse,
        SessionCapabilities,
    };

    smol::block_on(async {
        let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("known-session-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("Known", "1"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(SessionCapabilities::new()),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s-1")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_transport,
                "known",
                Vec::new(),
                std::env::temp_dir(),
                SessionSetupOptions::default(),
                &req_rx,
                &ev_tx,
            )
            .await
        });

        loop {
            if matches!(ev_rx.recv().await.unwrap(), AgentEvent::Connected { .. }) {
                break;
            }
        }

        // Send prompt to an unknown session ID (e.g. from before a crash/reconnect).
        req_tx
            .send(AgentRequest::Prompt {
                session_id: Some("stale-session".into()),
                content: "hello".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();

        let deadline = smol::Timer::after(Duration::from_secs(2));
        futures_util::pin_mut!(deadline);
        loop {
            let next = smol::future::race(async { Some(ev_rx.recv().await.ok()) }, async {
                (&mut deadline).await;
                None
            })
            .await;
            let Some(Some(ev)) = next else {
                panic!("timed out waiting for PromptRejected on unknown session");
            };
            match ev {
                AgentEvent::AuthRequired { .. } => {
                    panic!("unknown session prompt must not emit AuthRequired: {ev:?}");
                }
                AgentEvent::SessionEvent { session_id, event }
                    if session_id == "stale-session"
                        && matches!(*event, AgentEvent::PromptRejected { .. }) =>
                {
                    break;
                }
                _ => {}
            }
        }

        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
    });
}

#[test]
fn files_in_suggestions_are_shown_by_their_path() {
    use agent_client_protocol::v2::schema::{
        PromptSuggestion, PromptSuggestionsUpdate, ResourceLink,
    };

    let mut events = Vec::new();
    let link = |name: &str| {
        let link = ResourceLink::new(name, "file:///repo/Plan%20%232.md");
        PromptSuggestion::new(vec![ContentBlock::ResourceLink(link)])
    };
    handle_session_update(
        "s-1",
        SessionUpdate::PromptSuggestionsUpdate(PromptSuggestionsUpdate::new(vec![
            link("The plan"),
            link(""),
        ])),
        &mut |event| events.push(event),
    );
    let [AgentEvent::PromptSuggestionsUpdated(items)] = events.as_slice() else {
        panic!("{events:?}");
    };
    let path = PathBuf::from("/repo/Plan #2.md");
    assert_eq!(items[0].resource_labels, ["The plan"]);
    assert_eq!(items[0].resource_files, std::slice::from_ref(&path));
    assert_eq!(items[1].resource_labels, [path.display().to_string()]);
    assert_eq!(items[1].resource_files, [path]);
}

type SessionPage = Responder<agent_client_protocol::v2::schema::ListSessionsResponse>;

/// Connects to an agent with three pages of a session each. With `held`, the answers for further
/// pages are given by the test.
fn connect_to_agent_with_pages(
    held: Option<Sender<SessionPage>>,
) -> (
    Sender<AgentRequest>,
    async_channel::Receiver<AgentEvent>,
    [smol::Task<()>; 2],
) {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, InitializeResponse, ListSessionsResponse, NewSessionRequest,
        NewSessionResponse, SessionCapabilities, SessionInfo,
    };

    let (client_transport, agent_transport) = agent_client_protocol::Channel::duplex();
    let created = std::sync::atomic::AtomicUsize::new(0);
    let agent = smol::spawn(async move {
        let _ = Agent
            .v2()
            .name("agent-with-pages")
            .on_receive_request(
                async move |_req: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            _cx: ConnectionTo<Client>| {
                    let capabilities = AgentCapabilities::new().session(SessionCapabilities::new());
                    responder.respond(
                        InitializeResponse::new(
                            ProtocolVersion::V2,
                            Implementation::new("Pages", "1"),
                        )
                        .capabilities(capabilities),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_req: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            _cx: ConnectionTo<Client>| {
                    let n = created.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    responder.respond(NewSessionResponse::new(format!("new-{n}")))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: ListSessionsRequest,
                            responder: SessionPage,
                            _cx: ConnectionTo<Client>| {
                    if let Some(held) = held.as_ref().filter(|_| req.cursor.is_some()) {
                        let _ = held.try_send(responder);
                        return Ok(());
                    }
                    let page = req.cursor.map_or(1, |c| c.0.parse::<usize>().unwrap());
                    let cwd = AbsolutePath::new(std::env::temp_dir());
                    let session = SessionInfo::new(format!("page-{page}"), cwd);
                    let next = (page < 3).then(|| SessionListCursor::new((page + 1).to_string()));
                    responder.respond(ListSessionsResponse::new(vec![session]).next_cursor(next))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_to(agent_transport)
            .await;
    });
    let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
    let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
    let client = smol::spawn(async move {
        let _ = run_connection_with_transport(
            client_transport,
            "agent-with-pages",
            Vec::new(),
            std::env::temp_dir(),
            SessionSetupOptions::default(),
            &req_rx,
            &ev_tx,
        )
        .await;
    });
    (req_tx, ev_rx, [agent, client])
}

#[test]
fn a_page_is_only_added_to_the_list_it_was_asked_for() {
    use agent_client_protocol::v2::schema::{ListSessionsResponse, SessionInfo};

    smol::block_on(async {
        let (held_tx, held) = async_channel::unbounded();
        let (req_tx, ev_rx, _tasks) = connect_to_agent_with_pages(Some(held_tx));
        let ask = async |filter_cwd, cursor: Option<&str>| {
            let request = AgentRequest::ListSessions {
                filter_cwd,
                cursor: cursor.map(str::to_string),
                show_archived: false,
            };
            req_tx.send(request).await.unwrap();
        };
        // The sessions listed next, and whether they are a further page.
        let listed = async || loop {
            if let AgentEvent::SessionsListed {
                sessions, append, ..
            } = ev_rx.recv().await.unwrap()
            {
                let ids = sessions.into_iter().map(|s| s.session_id);
                return (ids.collect::<Vec<_>>(), append);
            }
        };
        // All requests sent before are with the agent, and none of its answers is listed.
        let settled = async || {
            let request = AgentRequest::Authenticate {
                method_id: "none".into(),
                method_name: "None".into(),
            };
            req_tx.send(request).await.unwrap();
            loop {
                match ev_rx.recv().await.unwrap() {
                    AgentEvent::AuthRequired { .. } => break,
                    AgentEvent::SessionsListed { .. } => panic!("not asked for any more"),
                    _ => {}
                }
            }
        };
        let answer = |page: SessionPage| {
            let session = SessionInfo::new("page-2", AbsolutePath::new(std::env::temp_dir()));
            let response = ListSessionsResponse::new(vec![session]);
            page.respond(response.next_cursor(SessionListCursor::new("3")))
                .unwrap();
        };
        let first = (vec!["page-1".to_string()], false);
        assert_eq!(listed().await, first);

        // The filter is changed while the page is on its way.
        ask(false, Some("2")).await;
        let late = held.recv().await.unwrap();
        ask(true, None).await;
        assert_eq!(listed().await, first);
        answer(late);
        settled().await;
        ask(true, Some("2")).await;
        let page = held.recv().await.unwrap();
        // The button is pressed twice.
        ask(true, Some("2")).await;
        settled().await;
        assert!(held.is_empty());
        answer(page);
        assert_eq!(listed().await, (vec!["page-2".to_string()], true));
    });
}

#[test]
fn a_new_session_keeps_the_pages_of_the_list() {
    smol::block_on(async {
        let (req_tx, ev_rx, _tasks) = connect_to_agent_with_pages(None);
        let mut list = crate::thread::SessionListState::default();
        let mut listed = async |request: Option<AgentRequest>| {
            if let Some(request) = request {
                req_tx.send(request).await.unwrap();
            }
            loop {
                if let AgentEvent::SessionsListed {
                    sessions,
                    next_cursor,
                    append,
                } = ev_rx.recv().await.unwrap()
                {
                    list.apply_listed(sessions, next_cursor, append);
                    let ids = list.sessions().iter().map(|s| s.session_id.clone());
                    return (
                        ids.collect::<Vec<_>>(),
                        list.next_cursor().map(str::to_string),
                    );
                }
            }
        };
        let page = |cursor: Option<&str>| {
            Some(AgentRequest::ListSessions {
                filter_cwd: false,
                cursor: cursor.map(str::to_string),
                show_archived: false,
            })
        };
        let first = (vec!["page-1".to_string()], Some("2".to_string()));
        let two = vec!["page-1".to_string(), "page-2".to_string()];
        assert_eq!(listed(None).await, first);
        assert_eq!(
            listed(page(Some("2"))).await,
            (two.clone(), Some("3".into()))
        );

        let new = AgentRequest::NewSession {
            cwd: None,
            setup: SessionSetupOptions::default(),
            delegation_id: None,
        };
        assert_eq!(listed(Some(new)).await, (two, Some("3".into())));
        // Another filter begins with its first page.
        assert_eq!(listed(page(None)).await, first);
    });
}

/// Connects to a remote agent that is offered `agentpool-local` and returns the results of the
/// tool `calls` it makes on every prompt. `requests` are sent first, one after the other; each one
/// has to open a session.
fn local_tool_results(
    cwd: PathBuf,
    setup: SessionSetupOptions,
    requests: Vec<AgentRequest>,
    calls: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, ForkSessionResponse,
        InitializeResponse, ListSessionsResponse, McpAcpCapabilities, McpCapabilities,
        McpServerAcpId, MessageMcpRequest, MessageMcpResponse, NewSessionResponse, PromptRequest,
        PromptResponse, ResumeSessionResponse, SessionCapabilities, SessionForkCapabilities,
        SessionOptionsCapabilities, SessionOptionsRequest, SessionOptionsResponse,
    };

    use crate::services::local_tools_mcp::LOCAL_TOOLS_MCP_SERVER_NAME;

    let offered = |servers: &[McpServer]| {
        servers.iter().find_map(|s| match s {
            McpServer::Acp(a) if a.name == LOCAL_TOOLS_MCP_SERVER_NAME => Some(a.server_id.clone()),
            _ => None,
        })
    };
    let count = calls.len();
    smol::block_on(async move {
        let (client_ch, agent_ch) = agent_client_protocol::Channel::duplex();
        let server: Arc<Mutex<Option<McpServerAcpId>>> = Arc::default();
        let (on_new, on_resume, on_fork) = (server.clone(), server.clone(), server.clone());
        let (result_tx, result_rx) = async_channel::unbounded();
        let agent_task = smol::spawn(async move {
            let _ = Agent
                .v2()
                .name("mock-remote-agent")
                .on_receive_request(
                    async move |_req: InitializeRequest,
                                responder: Responder<InitializeResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(
                            InitializeResponse::new(
                                ProtocolVersion::V2,
                                Implementation::new("RemoteAgent", "1"),
                            )
                            .capabilities(
                                AgentCapabilities::new().session(
                                    SessionCapabilities::new()
                                        .fork(SessionForkCapabilities::new())
                                        .options(SessionOptionsCapabilities::new())
                                        .mcp(McpCapabilities::new().acp(McpAcpCapabilities::new())),
                                ),
                            ),
                        )
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: SessionOptionsRequest,
                                responder: Responder<SessionOptionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(SessionOptionsResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: NewSessionRequest,
                                responder: Responder<NewSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        *on_new.lock().unwrap() = offered(&req.mcp_servers);
                        responder.respond(NewSessionResponse::new(SessionId::new("s-new")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ResumeSessionRequest,
                                responder: Responder<ResumeSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        *on_resume.lock().unwrap() = offered(&req.mcp_servers);
                        responder.respond(ResumeSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: ForkSessionRequest,
                                responder: Responder<ForkSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        *on_fork.lock().unwrap() = offered(&req.mcp_servers);
                        responder.respond(ForkSessionResponse::new(SessionId::new("s-fork")))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: ListSessionsRequest,
                                responder: Responder<ListSessionsResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(ListSessionsResponse::new(vec![]))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: CloseSessionRequest,
                                responder: Responder<CloseSessionResponse>,
                                _cx: ConnectionTo<Client>| {
                        responder.respond(CloseSessionResponse::new())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        responder.respond(PromptResponse::new("m-1"))?;
                        let id = server.lock().unwrap().clone().expect("local tools offered");
                        let (calls, result_tx, cx_task) =
                            (calls.clone(), result_tx.clone(), cx.clone());
                        cx.spawn(async move {
                            for (n, call) in calls.into_iter().enumerate() {
                                let request = MessageMcpRequest::new(
                                    id.clone(),
                                    format!("c-{n}"),
                                    "tools/call",
                                )
                                .params(call.as_object().unwrap().clone());
                                let answer = cx_task.send_request(request).block_task().await?;
                                if let MessageMcpResponse::Result { result, .. } = answer {
                                    let _ = result_tx.try_send(result);
                                }
                            }
                            Ok(())
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(agent_ch)
                .await;
        });

        let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
        let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
        let client_task = smol::spawn(async move {
            run_connection_with_transport(
                client_ch,
                "mock-remote-agent",
                Vec::new(),
                cwd,
                setup,
                &req_rx,
                &ev_tx,
            )
            .await
        });
        let next_event = async || {
            recv_event_timeout(&ev_rx, std::time::Duration::from_secs(20))
                .await
                .expect("an event")
        };
        while !matches!(
            next_event().await,
            AgentEvent::Connected { .. } | AgentEvent::Initialized { .. }
        ) {}
        let mut session = None;
        for request in requests {
            req_tx.send(request).await.unwrap();
            loop {
                match next_event().await {
                    AgentEvent::SessionResumed { session_id, .. }
                    | AgentEvent::SessionCreated { session_id, .. } => {
                        session = Some(session_id);
                        break;
                    }
                    AgentEvent::Error(err) => panic!("{err}"),
                    _ => {}
                }
            }
        }
        req_tx
            .send(AgentRequest::Prompt {
                session_id: session,
                content: "go".into(),
                files: vec![],
                skills: vec![],
            })
            .await
            .unwrap();
        let mut results = Vec::new();
        while results.len() < count {
            results.push(result_rx.recv().await.unwrap());
        }
        req_tx.send(AgentRequest::Disconnect).await.unwrap();
        let _ = client_task.await;
        drop(agent_task);
        results
    })
}

/// Folders `project`, `extra`, `new` and `listed` with a file `a.txt` each, below a fresh one.
fn local_tools_folders(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("agentpool-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    for folder in ["project", "extra", "new", "listed"] {
        std::fs::create_dir_all(base.join(folder)).unwrap();
        std::fs::write(base.join(folder).join("a.txt"), folder).unwrap();
    }
    std::fs::canonicalize(&base).unwrap()
}

#[test]
fn local_tools_reach_only_folders_chosen_on_this_machine() {
    let base = local_tools_folders("roots");
    let setup = SessionSetupOptions {
        local_tools: true,
        additional_directories: vec![base.join("extra")],
        ..Default::default()
    };
    let new = AgentRequest::NewSession {
        cwd: Some(base.join("new")),
        setup: setup.clone(),
        delegation_id: None,
    };
    // From `ask_agent`: another agent has named the folder.
    let delegated = AgentRequest::NewSession {
        cwd: Some(base.join("listed")),
        setup: setup.clone(),
        delegation_id: Some(1),
    };
    // The app takes these folders from the agent's session list.
    let resume = AgentRequest::ResumeSession {
        session_id: "s-old".into(),
        cwd: base.join("listed"),
        title: None,
        cursor: None,
        setup: setup.clone(),
    };
    let fork = AgentRequest::ForkSession {
        session_id: "s-old".into(),
        cwd: Some(base.join("listed")),
        cursor_id: None,
        setup: setup.clone(),
    };
    let calls: Vec<serde_json::Value> = ["project", "extra", "new", "listed"]
        .map(|folder| {
            let path = base.join(folder).join("a.txt");
            serde_json::json!({ "name": "read_file", "arguments": { "path": path } })
        })
        .to_vec();
    let readable = |setup: &SessionSetupOptions, requests: Vec<AgentRequest>| -> Vec<bool> {
        local_tool_results(base.join("project"), setup.clone(), requests, calls.clone())
            .iter()
            .map(|result| result["isError"] == false)
            .collect()
    };

    let all = readable(&setup, vec![new, delegated, resume.clone(), fork.clone()]);
    assert_eq!(all, [true, true, true, false]);

    // Also when the connection starts without a session of its own.
    let deferred = SessionSetupOptions {
        meta: None,
        defer_initial_session: true,
        ..setup
    };
    assert_eq!(
        readable(&deferred, vec![resume]),
        [true, true, false, false]
    );
    assert_eq!(readable(&deferred, vec![fork]), [true, true, false, false]);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn permission_ids_are_not_reused_by_a_later_connection() {
    use agent_client_protocol::v2::schema::{
        AgentCapabilities, CloseSessionRequest, CloseSessionResponse, InitializeResponse,
        ListSessionsResponse, NewSessionResponse, PermissionOption, PermissionOptionId,
        PromptRequest, PromptResponse, RequestPermissionRequest, SessionCapabilities,
    };

    /// Connects, prompts, and returns the id of the permission request and the answer the agent
    /// gets. `stale` is answered first.
    fn ask_once(stale: Option<u64>) -> (u64, String) {
        smol::block_on(async move {
            let (client_ch, agent_ch) = agent_client_protocol::Channel::duplex();
            let (answer_tx, answer_rx) = async_channel::unbounded::<String>();
            let agent_task = smol::spawn(async move {
                let _ = Agent
                    .v2()
                    .name("mock-asking-agent")
                    .on_receive_request(
                        async move |_req: InitializeRequest,
                                    responder: Responder<InitializeResponse>,
                                    _cx: ConnectionTo<Client>| {
                            responder.respond(
                                InitializeResponse::new(
                                    ProtocolVersion::V2,
                                    Implementation::new("Asking", "1"),
                                )
                                .capabilities(
                                    AgentCapabilities::new().session(SessionCapabilities::new()),
                                ),
                            )
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .on_receive_request(
                        async move |_req: NewSessionRequest,
                                    responder: Responder<NewSessionResponse>,
                                    _cx: ConnectionTo<Client>| {
                            responder.respond(NewSessionResponse::new(SessionId::new("s-1")))
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .on_receive_request(
                        async move |_req: ListSessionsRequest,
                                    responder: Responder<ListSessionsResponse>,
                                    _cx: ConnectionTo<Client>| {
                            responder.respond(ListSessionsResponse::new(vec![]))
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .on_receive_request(
                        async move |_req: CloseSessionRequest,
                                    responder: Responder<CloseSessionResponse>,
                                    _cx: ConnectionTo<Client>| {
                            responder.respond(CloseSessionResponse::new())
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .on_receive_request(
                        async move |req: PromptRequest,
                                    responder: Responder<PromptResponse>,
                                    cx: ConnectionTo<Client>| {
                            responder.respond(PromptResponse::new("m-1"))?;
                            let ask = RequestPermissionRequest::new(
                                req.session_id,
                                "Run command",
                                vec![PermissionOption::new(
                                    PermissionOptionId::new("allow"),
                                    "Allow",
                                    PermissionOptionKind::AllowOnce,
                                )],
                            );
                            let (cx_task, answer_tx) = (cx.clone(), answer_tx.clone());
                            cx.spawn(async move {
                                let answer = cx_task.send_request(ask).block_task().await?;
                                let _ = answer_tx.try_send(match answer.outcome {
                                    RequestPermissionOutcome::Selected(_) => "allowed".into(),
                                    _ => "cancelled".into(),
                                });
                                Ok(())
                            })
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .connect_to(agent_ch)
                    .await;
            });
            let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
            let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();
            let client_task = smol::spawn(async move {
                run_connection_with_transport(
                    client_ch,
                    "mock-asking-agent",
                    Vec::new(),
                    std::env::temp_dir(),
                    SessionSetupOptions::default(),
                    &req_rx,
                    &ev_tx,
                )
                .await
            });
            let respond = |request_id, decision| AgentRequest::RespondPermission {
                request_id,
                decision,
            };
            let id = loop {
                let ev = recv_event_timeout(&ev_rx, std::time::Duration::from_secs(20))
                    .await
                    .expect("an event");
                if matches!(ev, AgentEvent::Connected { .. }) {
                    let prompt = AgentRequest::Prompt {
                        session_id: None,
                        content: "go".into(),
                        files: vec![],
                        skills: vec![],
                    };
                    req_tx.send(prompt).await.unwrap();
                }
                if let AgentEvent::PermissionRequested(p) = unwrap_session_event(&ev) {
                    break p.request_id;
                }
            };
            if let Some(stale) = stale {
                let allow = PermissionDecision::Selected("allow".into());
                req_tx.send(respond(stale, allow)).await.unwrap();
            }
            let cancel = respond(id, PermissionDecision::Cancelled);
            req_tx.send(cancel).await.unwrap();
            let answer = answer_rx.recv().await.unwrap();
            req_tx.send(AgentRequest::Disconnect).await.unwrap();
            let _ = client_task.await;
            drop(agent_task);
            (id, answer)
        })
    }

    let (old_id, _) = ask_once(None);
    let (new_id, answer) = ask_once(Some(old_id));
    assert_eq!(
        answer, "cancelled",
        "the old answer reached request {new_id}"
    );
}

#[cfg(unix)]
#[test]
fn stdio_mcp_commands_are_looked_up_in_path_only() {
    use std::os::unix::fs::PermissionsExt as _;

    let base = local_tools_folders("mcp-command");
    let program = |folder: &str| {
        let path = base.join(folder).join("tool");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let link = base.join("extra/link");
    std::os::unix::fs::symlink(program("extra"), &link).unwrap();
    let caps = SessionCapabilitiesInfo {
        can_mcp_stdio: true,
        ..Default::default()
    };
    let sent = |command: &std::path::Path| {
        let config = McpServerConfig::Stdio {
            name: "tools".into(),
            command: command.to_path_buf(),
            args: vec![],
            env: Default::default(),
        };
        match &convert_mcp_servers(&[config], &caps, &McpAcpBridge::new())[..] {
            [McpServer::Stdio(server)] => server.command.0.clone(),
            other => panic!("{other:?}"),
        }
    };

    // Cargo runs tests in the folder of the crate, which has a `Cargo.toml`.
    assert!(std::path::Path::new("Cargo.toml").exists());
    assert_eq!(sent("Cargo.toml".as_ref()), PathBuf::from("Cargo.toml"));
    let sh = sent("sh".as_ref());
    assert!(sh.is_absolute() && sh.ends_with("sh"), "{}", sh.display());
    // `bin/python` of a virtualenv has to stay that path.
    assert_eq!(sent(&link), link);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn stop_reasons_have_their_acp_names() {
    let name = |update: serde_json::Value| {
        let update = serde_json::from_value(update).unwrap();
        match super::convert::convert_state_update(update) {
            SessionActivity::Idle { stop_reason } => stop_reason,
            other => panic!("{other:?}"),
        }
    };
    let idle = |reason: &str| serde_json::json!({ "state": "idle", "stopReason": reason });
    for reason in [
        "end_turn",
        "max_tokens",
        "cancelled",
        "refusal",
        "error",
        "_custom",
    ] {
        assert_eq!(name(idle(reason)).as_deref(), Some(reason));
    }
    let mut failed = idle("error");
    failed["error"] = serde_json::json!({ "code": -32603, "message": "out of quota" });
    assert_eq!(name(failed).as_deref(), Some("error: out of quota"));
    assert_eq!(name(serde_json::json!({ "state": "idle" })), None);
}
