//! ACP v2 client worker backed by `agent-client-protocol` (`unstable_protocol_v2`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::{MaybeUndefined, ProtocolVersion};
use agent_client_protocol::v2::schema::{
    AbsolutePath, ArchiveSessionRequest, AuthMethod, AvailableCommand, AvailableCommandInput,
    CancelSessionNotification, CancelTerminalRequest, CancelToolCallRequest,
    CancelledPermissionOutcome, ClientAuthCapabilities, ClientCapabilities,
    ClientSessionCapabilities, CommandsCapabilities, CommandsSkillCapabilities, CompactionStatus,
    CompleteElicitationNotification, ContentBlock, CreateElicitationRequest,
    CreateElicitationResponse, CursorId, DeleteSessionRequest, ElicitationAcceptAction,
    ElicitationAction, ElicitationCapabilities, ElicitationContentValue,
    ElicitationFormCapabilities, ElicitationMode, ElicitationPropertySchema,
    ElicitationUrlCapabilities, EmbeddedResourceResource, EnvVariable, ErrorCode,
    ForkSessionRequest, HttpHeader, Implementation, InitializeRequest, ListSessionsRequest,
    LoginAuthRequest, LogoutAuthRequest, McpServer, McpServerHttp, McpServerStdio,
    MessageMcpRequest, MessageMcpResponse, MultiSelectItems, NewSessionRequest,
    PermissionOptionKind, PlanEntryPriority, PlanEntryStatus, PlanUpdateContent,
    PromptSuggestionsCapabilities, ReplayFrom, ReplayFromStart, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, RequestPermissionSubject,
    ResumeSessionRequest, SelectedPermissionOutcome, SessionArchiveFilter, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOptions, SessionId, SessionInfo, SessionListCursor, SessionUpdate,
    SetSessionTitleRequest, SkillReference, StateUpdate, SystemPrompt, TerminalAuthCapabilities,
    TerminalId, TextContent, ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolKind,
    UnarchiveSessionRequest, UpdateSessionNotification,
};
use agent_client_protocol::v2::{
    ActiveSession, ConnectionTo, InitializeOutcome, Responder, SessionSetup,
};
use agent_client_protocol::{Agent, Client, ConnectTo};
use async_channel::{Receiver, Sender};
use base64::Engine as _;

use super::config::file_to_content_block;
use super::mcp_bridge::{AcpMcpServerSpec, McpAcpBridge};
use super::messages::{
    AgentEvent, AgentRequest, AuthMethodKindUi, AuthMethodUi, ConfigOptionKindUi, ConfigOptionUi,
    ConfigOptionValueUi, ConfigSelectOption, CostInfo, ElicitationChoice, ElicitationDecision,
    ElicitationField, ElicitationFieldKind, ElicitationModeUi, ElicitationValue, FieldPatch,
    McpServerConfig, PendingElicitation, PendingPermission, PermissionDecision, PermissionOptionUi,
    PlanContentUi, PlanItemStatus, PlanItemUi, PlanSnapshot, PromptCapabilitiesInfo,
    SessionActivity, SessionCapabilitiesInfo, SessionSetupOptions, SessionSummary, SlashCommandUi,
    TerminalExitInfo, ToolCallBlock, ToolCallLocationUi,
};
use super::profiles::AgentLaunchTarget;
use super::registry::{
    current_platform_key, default_cache_dir, fetch_registry, resolve_registry_agent,
};

type PendingPermissions = Arc<Mutex<HashMap<u64, Sender<PermissionDecision>>>>;
type PendingElicitations = Arc<Mutex<HashMap<u64, Sender<ElicitationDecision>>>>;

enum ConnectionExit {
    Disconnected,
    Reconnect {
        target: AgentLaunchTarget,
        cwd: PathBuf,
        setup: SessionSetupOptions,
    },
    Shutdown,
}

/// Long-running background task that owns the ACP v2 agent connection lifecycle.
pub async fn run_acp_worker(request_rx: Receiver<AgentRequest>, event_tx: Sender<AgentEvent>) {
    let mut pending_connect: Option<(AgentLaunchTarget, PathBuf, SessionSetupOptions)> = None;

    loop {
        let (target, cwd, setup) = match pending_connect.take() {
            Some(target) => target,
            None => match wait_for_connect(&request_rx, &event_tx).await {
                Some(target) => target,
                None => break,
            },
        };

        let _ = event_tx.try_send(AgentEvent::Connecting {
            command: target.display_label(),
        });

        match run_single_connection(target, cwd, setup, &request_rx, &event_tx).await {
            Ok(ConnectionExit::Reconnect { target, cwd, setup }) => {
                pending_connect = Some((target, cwd, setup));
            }
            Ok(ConnectionExit::Disconnected) => {
                let _ = event_tx.try_send(AgentEvent::Disconnected { reason: None });
            }
            Ok(ConnectionExit::Shutdown) => break,
            Err(err) => {
                tracing::error!("ACP v2 connection error: {err}");
                let _ = event_tx.try_send(AgentEvent::Error(format!("{err}")));
                let _ = event_tx.try_send(AgentEvent::Disconnected {
                    reason: Some(format!("{err}")),
                });
            }
        }
    }
}

async fn wait_for_connect(
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
) -> Option<(AgentLaunchTarget, PathBuf, SessionSetupOptions)> {
    while let Ok(req) = request_rx.recv().await {
        match req {
            AgentRequest::Connect { target, cwd, setup } => return Some((target, cwd, setup)),
            AgentRequest::Prompt { .. } => {
                let _ = event_tx.try_send(AgentEvent::Error(
                    "Not connected to an ACP v2 agent. Select an agent or enter a command and click Connect."
                        .to_string(),
                ));
            }
            AgentRequest::Disconnect
            | AgentRequest::Authenticate { .. }
            | AgentRequest::RetrySession
            | AgentRequest::Logout
            | AgentRequest::Cancel
            | AgentRequest::CancelSubagent { .. }
            | AgentRequest::CancelToolCall { .. }
            | AgentRequest::CancelTerminal { .. }
            | AgentRequest::NewSession { .. }
            | AgentRequest::ListSessions { .. }
            | AgentRequest::ResumeSession { .. }
            | AgentRequest::ForkSession { .. }
            | AgentRequest::SetSessionTitle { .. }
            | AgentRequest::ArchiveSession { .. }
            | AgentRequest::UnarchiveSession { .. }
            | AgentRequest::DeleteSession { .. }
            | AgentRequest::SetConfigOption { .. }
            | AgentRequest::RespondPermission { .. }
            | AgentRequest::RespondElicitation { .. } => {}
        }
    }
    None
}

async fn run_single_connection(
    target: AgentLaunchTarget,
    cwd: PathBuf,
    setup: SessionSetupOptions,
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
) -> anyhow::Result<ConnectionExit> {
    let resolved_target = match target {
        AgentLaunchTarget::Registry {
            name,
            registry_id,
            env,
        } => {
            let _ = event_tx.try_send(AgentEvent::Connecting {
                command: format!("{name} (resolving from ACP Registry...)"),
            });
            let resolved = smol::unblock(move || -> anyhow::Result<AgentLaunchTarget> {
                let cache_dir = default_cache_dir();
                let mut index = fetch_registry(&cache_dir, false)?;
                let mut found = index
                    .agents
                    .iter()
                    .find(|a| a.id == registry_id)
                    .cloned();
                if found.is_none() {
                    // Retry with a forced refresh in case the agent was newly added to the registry.
                    index = fetch_registry(&cache_dir, true)?;
                    found = index
                        .agents
                        .iter()
                        .find(|a| a.id == registry_id)
                        .cloned();
                }
                let Some(agent) = found else {
                    anyhow::bail!(
                        "ACP Registry agent `{registry_id}` was not found in the official registry."
                    );
                };
                let platform = current_platform_key();
                resolve_registry_agent(&agent, &env, &cache_dir, &platform)
            })
            .await?;
            let _ = event_tx.try_send(AgentEvent::Connecting {
                command: resolved.display_label(),
            });
            resolved
        }
        other => other,
    };

    let agent = resolved_target.to_acp_agent()?;
    let base_command = resolved_target.base_command();
    let extra_env = resolved_target.env_pairs();
    run_connection_with_transport(
        agent,
        &base_command,
        extra_env,
        cwd,
        setup,
        request_rx,
        event_tx,
    )
    .await
}

/// Core ACP v2 connection loop generic over any [`ConnectTo<Client>`] transport
/// (subprocess `AcpAgent` in production, or in-process `Channel` in tests).
async fn run_connection_with_transport<T: ConnectTo<Client>>(
    transport: T,
    base_command: &str,
    extra_env: Vec<(String, String)>,
    cwd: PathBuf,
    initial_setup: SessionSetupOptions,
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
) -> anyhow::Result<ConnectionExit> {
    run_connection_with_transport_and_bridge(
        transport,
        base_command,
        extra_env,
        cwd,
        initial_setup,
        McpAcpBridge::new(),
        request_rx,
        event_tx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_connection_with_transport_and_bridge<T: ConnectTo<Client>>(
    transport: T,
    base_command: &str,
    extra_env: Vec<(String, String)>,
    cwd: PathBuf,
    initial_setup: SessionSetupOptions,
    mcp_bridge: McpAcpBridge,
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
) -> anyhow::Result<ConnectionExit> {
    let base_command = base_command.to_string();
    let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

    let pending_permissions: PendingPermissions = Arc::new(Mutex::new(HashMap::new()));
    let next_permission_id = Arc::new(AtomicU64::new(1));
    let pending_elicitations: PendingElicitations = Arc::new(Mutex::new(HashMap::new()));
    let next_elicitation_id = Arc::new(AtomicU64::new(1));
    let active_session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let subagent_routing: Arc<Mutex<(Option<String>, HashSet<String>)>> =
        Arc::new(Mutex::new((None, HashSet::new())));

    let notif_tx = event_tx.clone();
    let notif_sid = active_session_id.clone();
    let notif_subagents = subagent_routing.clone();
    let perm_tx = event_tx.clone();
    let perm_map = pending_permissions.clone();
    let perm_counter = next_permission_id.clone();
    let elicit_tx = event_tx.clone();
    let elicit_complete_tx = event_tx.clone();
    let elicit_map = pending_elicitations.clone();
    let elicit_counter = next_elicitation_id.clone();
    let mcp_handler_bridge = mcp_bridge.clone();
    let mcp_tx = event_tx.clone();
    let cmd_mcp_bridge = mcp_bridge.clone();

    let exit_slot: Arc<Mutex<Option<ConnectionExit>>> = Arc::new(Mutex::new(None));
    let exit_slot_inner = exit_slot.clone();
    let cmd_rx = request_rx.clone();
    let cmd_tx = event_tx.clone();
    let cmd_perm_map = pending_permissions.clone();
    let cmd_elicit_map = pending_elicitations.clone();
    let cmd_sid = active_session_id.clone();

    let result = Client
        .v2()
        .name("chatai")
        .on_receive_notification(
            async move |notification: UpdateSessionNotification, _cx: ConnectionTo<Agent>| {
                let sid = notification.session_id.0.as_ref();
                let active_root = notif_sid.lock().ok().and_then(|g| g.clone());
                let matches_active = active_root.as_deref().map(|id| id == sid).unwrap_or(true);

                let is_known_subagent = {
                    let mut route = notif_subagents.lock().unwrap_or_else(|e| e.into_inner());
                    if route.0 != active_root {
                        route.0 = active_root.clone();
                        route.1.clear();
                    }
                    let known = !matches_active && route.1.contains(sid);
                    if matches_active || known {
                        register_announced_subagents(&notification.update, &mut route.1);
                    }
                    known
                };

                if is_known_subagent {
                    let (sub_tx, sub_rx) = async_channel::unbounded::<AgentEvent>();
                    handle_session_update(sid, notification.update, &sub_tx);
                    while let Ok(ev) = sub_rx.try_recv() {
                        let _ = notif_tx.try_send(AgentEvent::SubagentEvent {
                            session_id: sid.to_string(),
                            event: Box::new(ev),
                        });
                    }
                } else if matches!(notification.update, SessionUpdate::SessionInfoUpdate(_))
                    || matches_active
                {
                    handle_session_update(sid, notification.update, &notif_tx);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_notification(
            async move |notification: CompleteElicitationNotification, _cx: ConnectionTo<Agent>| {
                let _ = elicit_complete_tx.try_send(AgentEvent::ElicitationCompleted {
                    elicitation_id: notification.elicitation_id.0.to_string(),
                });
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest,
                        responder: Responder<RequestPermissionResponse>,
                        connection: ConnectionTo<Agent>| {
                let request_id = perm_counter.fetch_add(1, Ordering::Relaxed);
                let (decision_tx, decision_rx) = async_channel::bounded::<PermissionDecision>(1);

                if let Ok(mut guard) = perm_map.lock() {
                    guard.insert(request_id, decision_tx);
                }

                // Per ACP v2 spec, apply ToolCallPermissionSubject updates before showing prompt.
                let mut description = request.description.clone();
                if let Some(subject) = &request.subject {
                    match subject {
                        RequestPermissionSubject::ToolCall(tc_subject) => {
                            emit_tool_call_update(tc_subject.tool_call.clone(), &perm_tx);
                        }
                        RequestPermissionSubject::Command(cmd_subject) => {
                            let cmd_line = format!(
                                "Command: `{}` (in `{}`)",
                                cmd_subject.command,
                                cmd_subject.cwd.0.display()
                            );
                            description = Some(match description {
                                Some(desc) => format!("{desc}\n{cmd_line}"),
                                None => cmd_line,
                            });
                        }
                        _ => {}
                    }
                }

                let options = request
                    .options
                    .iter()
                    .map(|opt| PermissionOptionUi {
                        option_id: opt.option_id.to_string(),
                        name: opt.name.clone(),
                        is_allow: matches!(
                            opt.kind,
                            PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways
                        ),
                    })
                    .collect();

                let _ = perm_tx.try_send(AgentEvent::PermissionRequested(PendingPermission {
                    request_id,
                    title: request.title,
                    description,
                    options,
                }));

                // Spawn so we don't block the JSON-RPC dispatch loop while awaiting user input,
                // and race against peer `$/cancel_request` via `responder.cancellation()`.
                let perm_map_cleanup = perm_map.clone();
                let perm_cancel_tx = perm_tx.clone();
                let cancellation = responder.cancellation();
                connection.spawn(async move {
                    enum WaitOutcome {
                        User(Result<PermissionDecision, async_channel::RecvError>),
                        PeerCancelled,
                    }

                    let outcome = smol::future::race(
                        async { WaitOutcome::User(decision_rx.recv().await) },
                        async {
                            cancellation.cancelled().await;
                            WaitOutcome::PeerCancelled
                        },
                    )
                    .await;

                    if let Ok(mut guard) = perm_map_cleanup.lock() {
                        guard.remove(&request_id);
                    }

                    match outcome {
                        WaitOutcome::PeerCancelled => {
                            let _ = perm_cancel_tx
                                .try_send(AgentEvent::PermissionCancelled { request_id });
                            responder.respond_with_error(
                                agent_client_protocol::Error::request_cancelled(),
                            )
                        }
                        WaitOutcome::User(Ok(PermissionDecision::Selected(option_id))) => {
                            responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Selected(
                                    SelectedPermissionOutcome::new(option_id),
                                ),
                            ))
                        }
                        WaitOutcome::User(Ok(PermissionDecision::Cancelled) | Err(_)) => {
                            responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Cancelled(
                                    CancelledPermissionOutcome::new(),
                                ),
                            ))
                        }
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: CreateElicitationRequest,
                        responder: Responder<CreateElicitationResponse>,
                        connection: ConnectionTo<Agent>| {
                let request_id = elicit_counter.fetch_add(1, Ordering::Relaxed);
                let Some(pending) = convert_elicitation_request(request_id, &request) else {
                    return responder.respond(CreateElicitationResponse::new(
                        ElicitationAction::Decline,
                    ));
                };

                let (decision_tx, decision_rx) = async_channel::bounded::<ElicitationDecision>(1);
                if let Ok(mut guard) = elicit_map.lock() {
                    guard.insert(request_id, decision_tx);
                }

                let _ = elicit_tx.try_send(AgentEvent::ElicitationRequested(pending));

                let elicit_map_cleanup = elicit_map.clone();
                let elicit_cancel_tx = elicit_tx.clone();
                let cancellation = responder.cancellation();
                connection.spawn(async move {
                    enum WaitOutcome {
                        User(Result<ElicitationDecision, async_channel::RecvError>),
                        PeerCancelled,
                    }

                    let outcome = smol::future::race(
                        async { WaitOutcome::User(decision_rx.recv().await) },
                        async {
                            cancellation.cancelled().await;
                            WaitOutcome::PeerCancelled
                        },
                    )
                    .await;

                    if let Ok(mut guard) = elicit_map_cleanup.lock() {
                        guard.remove(&request_id);
                    }

                    match outcome {
                        WaitOutcome::PeerCancelled => {
                            let _ = elicit_cancel_tx
                                .try_send(AgentEvent::ElicitationCancelled { request_id });
                            responder.respond_with_error(
                                agent_client_protocol::Error::request_cancelled(),
                            )
                        }
                        WaitOutcome::User(decision) => responder.respond(
                            elicitation_decision_to_response(
                                decision.unwrap_or(ElicitationDecision::Cancel),
                            ),
                        ),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: MessageMcpRequest,
                        responder: Responder<MessageMcpResponse>,
                        connection: ConnectionTo<Agent>| {
                let bridge = mcp_handler_bridge.clone();
                let tx = mcp_tx.clone();
                connection.spawn(async move {
                    let server_id = request.server_id.to_string();
                    let method = request.method.clone();
                    let cancelled = responder.cancellation();
                    let outcome = smol::future::race(
                        async { Some(bridge.handle_request(request).await) },
                        async {
                            cancelled.cancelled().await;
                            None
                        },
                    )
                    .await;
                    match outcome {
                        None => responder
                            .respond_with_error(agent_client_protocol::Error::request_cancelled()),
                        Some(Ok(resp)) => {
                            let is_error = matches!(resp, MessageMcpResponse::Error { .. });
                            let _ = tx.try_send(AgentEvent::McpMessageHandled {
                                server_id,
                                method,
                                is_error,
                            });
                            responder.respond(resp)
                        }
                        Some(Err(err)) => {
                            let _ = tx.try_send(AgentEvent::McpMessageHandled {
                                server_id,
                                method,
                                is_error: true,
                            });
                            responder.respond_with_error(err)
                        }
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(transport, move |connection: ConnectionTo<Agent>| async move {
            // 1. ACP v2 Handshake (advertising terminal auth, form/url elicitation, prompt suggestions, agent skills)
            let init_req = InitializeRequest::new(
                ProtocolVersion::V2,
                Implementation::new("chatai", env!("CARGO_PKG_VERSION")),
            )
            .capabilities(
                ClientCapabilities::new()
                    .auth(ClientAuthCapabilities::new().terminal(TerminalAuthCapabilities::new()))
                    .elicitation(
                        ElicitationCapabilities::new()
                            .form(ElicitationFormCapabilities::new())
                            .url(ElicitationUrlCapabilities::new()),
                    )
                    .session(
                        ClientSessionCapabilities::new()
                            .prompt_suggestions(PromptSuggestionsCapabilities::new())
                            .commands(
                                CommandsCapabilities::new()
                                    .skill(CommandsSkillCapabilities::new()),
                            ),
                    ),
            );
            let InitializeOutcome::Initialized(init_resp) =
                connection.send_initialize(init_req).block_task().await?
            else {
                return Err(agent_client_protocol::Error::invalid_params()
                    .data("agent does not support ACP protocol v2"));
            };

            let Some(session_caps) = init_resp.capabilities.session.as_ref() else {
                return Err(agent_client_protocol::Error::invalid_params()
                    .data("agent did not advertise ACP v2 session capabilities"));
            };

            let capabilities = SessionCapabilitiesInfo {
                can_delete_session: session_caps.delete.is_some(),
                can_fork_session: session_caps.fork.is_some(),
                can_set_title: session_caps.title.is_some(),
                can_archive_session: session_caps.archive.is_some(),
                can_additional_directories: session_caps.additional_directories.is_some(),
                can_system_prompt: session_caps.system_prompt.is_some(),
                can_mcp_stdio: session_caps
                    .mcp
                    .as_ref()
                    .and_then(|m| m.stdio.as_ref())
                    .is_some(),
                can_mcp_http: session_caps
                    .mcp
                    .as_ref()
                    .and_then(|m| m.http.as_ref())
                    .is_some(),
                can_mcp_acp: session_caps
                    .mcp
                    .as_ref()
                    .and_then(|m| m.acp.as_ref())
                    .is_some(),
                prompt: PromptCapabilitiesInfo {
                    image: session_caps
                        .prompt
                        .as_ref()
                        .and_then(|p| p.image.as_ref())
                        .is_some(),
                    audio: session_caps
                        .prompt
                        .as_ref()
                        .and_then(|p| p.audio.as_ref())
                        .is_some(),
                    embedded_context: session_caps
                        .prompt
                        .as_ref()
                        .and_then(|p| p.embedded_context.as_ref())
                        .is_some(),
                    skill: session_caps
                        .prompt
                        .as_ref()
                        .and_then(|p| p.skill.as_ref())
                        .is_some(),
                },
            };

            let agent_name = init_resp
                .info
                .title
                .clone()
                .unwrap_or_else(|| init_resp.info.name.clone());
            let agent_version =
                (!init_resp.info.version.is_empty()).then(|| init_resp.info.version.clone());
            let auth_methods =
                convert_auth_methods(&base_command, &extra_env, init_resp.auth_methods);

            // 2. Attempt to create initial v2 session (may return AuthRequired -32000)
            let mut session: Option<ActiveSession<Agent>> = None;
            let mut last_config_options: Vec<ConfigOptionUi> = Vec::new();
            let mut last_commands: Vec<SlashCommandUi> = Vec::new();
            let mut list_filter_cwd = true;
            let mut list_show_archived = false;
            let mut last_setup = initial_setup;

            match connection
                .build_session_from(build_new_session_request(
                    &abs_cwd,
                    &last_setup,
                    &capabilities,
                    &cmd_mcp_bridge,
                ))
                .start_session()
                .block_task()
                .await
            {
                Ok(SessionSetup {
                    session: opened,
                    response,
                    ..
                }) => {
                    let sid = opened.session_id().to_string();
                    if let Ok(mut guard) = cmd_sid.lock() {
                        *guard = Some(sid.clone());
                    }
                    last_config_options = convert_config_options(response.config_options);
                    last_commands = convert_available_commands(response.available_commands);
                    session = Some(opened);
                    let _ = cmd_tx.try_send(AgentEvent::Connected {
                        agent_name: agent_name.clone(),
                        agent_version: agent_version.clone(),
                        session_id: sid,
                        config_options: last_config_options.clone(),
                        available_commands: last_commands.clone(),
                        auth_methods: auth_methods.clone(),
                        capabilities: capabilities.clone(),
                    });
                    // Populate the sessions sidebar right after initial connection.
                    fetch_session_list(
                        &connection,
                        Some(&abs_cwd),
                        None,
                        list_show_archived,
                        capabilities.can_archive_session,
                        &cmd_tx,
                    )
                    .await;
                }
                Err(err) if err.code == ErrorCode::AuthRequired => {
                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                        agent_name: agent_name.clone(),
                        agent_version: agent_version.clone(),
                        methods: auth_methods.clone(),
                        message: Some(err.message),
                    });
                }
                Err(err) => return Err(err),
            }

            // 3. Process UI commands until disconnected, reconnected, or terminated
            let exit = loop {
                enum LoopEvent {
                    Request(Result<AgentRequest, async_channel::RecvError>),
                    Terminated,
                }

                let next = smol::future::race(
                    async { LoopEvent::Request(cmd_rx.recv().await) },
                    async {
                        connection.terminated().await;
                        LoopEvent::Terminated
                    },
                )
                .await;

                match next {
                    LoopEvent::Terminated => break ConnectionExit::Disconnected,
                    LoopEvent::Request(Err(_)) => break ConnectionExit::Shutdown,
                    LoopEvent::Request(Ok(req)) => match req {
                        AgentRequest::Connect { target, cwd, setup } => {
                            if let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                            }
                            break ConnectionExit::Reconnect { target, cwd, setup };
                        }
                        AgentRequest::Disconnect => {
                            if let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                            }
                            break ConnectionExit::Disconnected;
                        }
                        AgentRequest::Authenticate {
                            method_id,
                            method_name,
                        } => {
                            let _ = cmd_tx.try_send(AgentEvent::AuthInProgress { method_name });
                            match connection
                                .send_request(LoginAuthRequest::new(method_id))
                                .block_task()
                                .await
                            {
                                Ok(_) => {
                                    ensure_session_connected(
                                        &connection,
                                        &abs_cwd,
                                        &last_setup,
                                        &mut session,
                                        &mut last_config_options,
                                        &mut last_commands,
                                        &cmd_sid,
                                        &cmd_tx,
                                        &agent_name,
                                        &agent_version,
                                        &auth_methods,
                                        &capabilities,
                                        &cmd_mcp_bridge,
                                        list_filter_cwd,
                                        list_show_archived,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some(format!("Authentication failed: {err}")),
                                    });
                                }
                            }
                        }
                        AgentRequest::RetrySession => {
                            ensure_session_connected(
                                &connection,
                                &abs_cwd,
                                &last_setup,
                                &mut session,
                                &mut last_config_options,
                                &mut last_commands,
                                &cmd_sid,
                                &cmd_tx,
                                &agent_name,
                                &agent_version,
                                &auth_methods,
                                &capabilities,
                                &cmd_mcp_bridge,
                                list_filter_cwd,
                                list_show_archived,
                            )
                            .await;
                        }
                        AgentRequest::Logout => {
                            if let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                            }
                            if let Ok(mut guard) = cmd_sid.lock() {
                                *guard = None;
                            }
                            match connection
                                .send_request(LogoutAuthRequest::new())
                                .block_task()
                                .await
                            {
                                Ok(_) => {
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some("Signed out. Choose a sign-in method to continue.".to_string()),
                                    });
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Sign out failed: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::Prompt {
                            content,
                            files,
                            skills,
                        } => {
                            let Some(active) = &session else {
                                let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                    agent_name: agent_name.clone(),
                                    agent_version: agent_version.clone(),
                                    methods: auth_methods.clone(),
                                    message: Some("Authentication is required before sending prompts.".to_string()),
                                });
                                continue;
                            };

                            let mut blocks = Vec::new();
                            for skill in skills {
                                let name = skill.trim();
                                if !name.is_empty() {
                                    blocks.push(ContentBlock::Skill(SkillReference::new(
                                        name.to_string(),
                                    )));
                                }
                            }
                            if !content.is_empty() || blocks.is_empty() {
                                blocks.push(ContentBlock::Text(TextContent::new(content)));
                            }
                            for path in files {
                                blocks.push(file_to_content_block(&path, &capabilities.prompt));
                            }

                            // In ACP v2, `session/prompt` returns once accepted with the canonical `message_id`;
                            // output and idle completion arrive asynchronously via `session/update`.
                            match active.send_prompt_blocks(blocks).block_task().await {
                                Ok(resp) => {
                                    let _ = cmd_tx.try_send(AgentEvent::PromptAccepted {
                                        message_id: resp.message_id.to_string(),
                                    });
                                }
                                Err(err) if err.code == ErrorCode::AuthRequired => {
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some(err.message),
                                    });
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Prompt rejected: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::Cancel => {
                            if let Some(active) = &session
                                && let Err(err) = active.cancel_active_work()
                            {
                                let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                    "Failed to cancel work: {err}"
                                )));
                            }
                        }
                        AgentRequest::CancelSubagent { session_id } => {
                            let notif =
                                CancelSessionNotification::new(SessionId::new(session_id.clone()));
                            if let Err(err) = connection.send_notification(notif) {
                                let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                    "Failed to cancel subagent `{session_id}`: {err}"
                                )));
                            }
                        }
                        AgentRequest::CancelToolCall { tool_call_id } => {
                            if let Some(active) = &session {
                                let req = CancelToolCallRequest::new(
                                    active.session_id().clone(),
                                    tool_call_id.clone(),
                                );
                                if let Err(err) = connection.send_request(req).block_task().await {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to cancel tool call `{tool_call_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::CancelTerminal { terminal_id } => {
                            if let Some(active) = &session {
                                let req = CancelTerminalRequest::new(
                                    active.session_id().clone(),
                                    TerminalId::new(terminal_id.clone()),
                                );
                                if let Err(err) = connection.send_request(req).block_task().await {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to cancel terminal `{terminal_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::NewSession { setup } => {
                            last_setup = setup;
                            if let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                            }
                            match connection
                                .build_session_from(build_new_session_request(
                                    &abs_cwd,
                                    &last_setup,
                                    &capabilities,
                                    &cmd_mcp_bridge,
                                ))
                                .start_session()
                                .block_task()
                                .await
                            {
                                Ok(SessionSetup {
                                    session: new_session,
                                    response,
                                    ..
                                }) => {
                                    let sid = new_session.session_id().to_string();
                                    if let Ok(mut guard) = cmd_sid.lock() {
                                        *guard = Some(sid.clone());
                                    }
                                    last_config_options =
                                        convert_config_options(response.config_options);
                                    last_commands =
                                        convert_available_commands(response.available_commands);
                                    session = Some(new_session);
                                    let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                        session_id: sid,
                                        config_options: last_config_options.clone(),
                                        available_commands: last_commands.clone(),
                                    });
                                    let filter = list_filter_cwd.then_some(abs_cwd.as_path());
                                    fetch_session_list(
                                        &connection,
                                        filter,
                                        None,
                                        list_show_archived,
                                        capabilities.can_archive_session,
                                        &cmd_tx,
                                    )
                                    .await;
                                }
                                Err(err) if err.code == ErrorCode::AuthRequired => {
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some(err.message),
                                    });
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to create new session: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::ListSessions {
                            filter_cwd,
                            cursor,
                            show_archived,
                        } => {
                            list_filter_cwd = filter_cwd;
                            list_show_archived = show_archived;
                            let filter = filter_cwd.then_some(abs_cwd.as_path());
                            fetch_session_list(
                                &connection,
                                filter,
                                cursor,
                                list_show_archived,
                                capabilities.can_archive_session,
                                &cmd_tx,
                            )
                            .await;
                        }
                        AgentRequest::ResumeSession {
                            session_id,
                            cwd: session_cwd,
                            title,
                            cursor,
                            setup,
                        } => {
                            last_setup = setup;
                            let previous_sid = session.as_ref().map(|s| s.session_id().to_string());
                            if previous_sid.as_deref() == Some(session_id.as_str()) {
                                continue;
                            }
                            if let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                            }
                            // Set active session ID and notify UI *before* sending `session/resume`
                            // so replayed `session/update` notifications arriving before the
                            // `ResumeSessionResponse` are captured into the freshly reset thread.
                            if let Ok(mut guard) = cmd_sid.lock() {
                                *guard = Some(session_id.clone());
                            }
                            let _ = cmd_tx.try_send(AgentEvent::SessionResuming {
                                session_id: session_id.clone(),
                                title: title.clone(),
                            });

                            let resume_cwd =
                                std::fs::canonicalize(&session_cwd).unwrap_or(session_cwd);
                            let req = build_resume_session_request(
                                &session_id,
                                &resume_cwd,
                                cursor.as_deref(),
                                &last_setup,
                                &capabilities,
                                &cmd_mcp_bridge,
                            );

                            match connection
                                .resume_session_from(req)
                                .start_session()
                                .block_task()
                                .await
                            {
                                Ok(SessionSetup {
                                    session: resumed,
                                    response,
                                    ..
                                }) => {
                                    let sid = resumed.session_id().to_string();
                                    if let Ok(mut guard) = cmd_sid.lock() {
                                        *guard = Some(sid.clone());
                                    }
                                    last_config_options =
                                        convert_config_options(response.config_options);
                                    last_commands =
                                        convert_available_commands(response.available_commands);
                                    session = Some(resumed);
                                    let _ = cmd_tx.try_send(AgentEvent::SessionResumed {
                                        session_id: sid,
                                        title,
                                        config_options: last_config_options.clone(),
                                        available_commands: last_commands.clone(),
                                    });
                                }
                                Err(err) if err.code == ErrorCode::AuthRequired => {
                                    if let Ok(mut guard) = cmd_sid.lock() {
                                        *guard = None;
                                    }
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some(err.message),
                                    });
                                }
                                Err(err) => {
                                    if let Ok(mut guard) = cmd_sid.lock() {
                                        *guard = None;
                                    }
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to resume session `{session_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::ForkSession {
                            session_id,
                            cwd: fork_cwd,
                            cursor_id,
                            setup,
                        } => {
                            if !capabilities.can_fork_session {
                                let _ = cmd_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.fork support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            last_setup = setup;
                            let target_cwd = fork_cwd
                                .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
                                .unwrap_or_else(|| abs_cwd.clone());
                            let req = build_fork_session_request(
                                &session_id,
                                &target_cwd,
                                cursor_id.as_deref(),
                                &last_setup,
                                &capabilities,
                                &cmd_mcp_bridge,
                            );

                            match connection
                                .fork_session_from(req)
                                .start_session()
                                .block_task()
                                .await
                            {
                                Ok(SessionSetup {
                                    session: forked,
                                    response,
                                    ..
                                }) => {
                                    if let Some(active) = session.take() {
                                        let _ = active.close().block_task().await;
                                    }
                                    let sid = forked.session_id().to_string();
                                    if let Ok(mut guard) = cmd_sid.lock() {
                                        *guard = Some(sid.clone());
                                    }
                                    last_config_options =
                                        convert_config_options(response.config_options);
                                    last_commands =
                                        convert_available_commands(response.available_commands);
                                    session = Some(forked);
                                    let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                        session_id: sid,
                                        config_options: last_config_options.clone(),
                                        available_commands: last_commands.clone(),
                                    });
                                    let filter = list_filter_cwd.then_some(abs_cwd.as_path());
                                    fetch_session_list(
                                        &connection,
                                        filter,
                                        None,
                                        list_show_archived,
                                        capabilities.can_archive_session,
                                        &cmd_tx,
                                    )
                                    .await;
                                }
                                Err(err) if err.code == ErrorCode::AuthRequired => {
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some(err.message),
                                    });
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to fork session `{session_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::SetSessionTitle { session_id, title } => {
                            if !capabilities.can_set_title {
                                let _ = cmd_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.title support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            match connection
                                .send_request(SetSessionTitleRequest::new(
                                    session_id.clone(),
                                    title,
                                ))
                                .block_task()
                                .await
                            {
                                Ok(resp) => {
                                    let _ = cmd_tx.try_send(AgentEvent::SessionInfoUpdated {
                                        session_id,
                                        title: FieldPatch::Set(resp.title),
                                        updated_at: FieldPatch::Unchanged,
                                    });
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to rename session `{session_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::ArchiveSession { session_id } => {
                            if !capabilities.can_archive_session {
                                let _ = cmd_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.archive support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            let archiving_active = session
                                .as_ref()
                                .is_some_and(|s| s.session_id().0.as_ref() == session_id.as_str());
                            match connection
                                .send_request(ArchiveSessionRequest::new(session_id.clone()))
                                .block_task()
                                .await
                            {
                                Ok(_) => {
                                    if archiving_active {
                                        session = None;
                                        if let Ok(mut guard) = cmd_sid.lock() {
                                            *guard = None;
                                        }
                                    }
                                    let _ = cmd_tx.try_send(AgentEvent::SessionArchived {
                                        session_id: session_id.clone(),
                                        archived: true,
                                    });
                                    if archiving_active {
                                        if let Ok(SessionSetup {
                                            session: new_session,
                                            response,
                                            ..
                                        }) = connection
                                            .build_session_from(build_new_session_request(
                                                &abs_cwd,
                                                &last_setup,
                                                &capabilities,
                                                &cmd_mcp_bridge,
                                            ))
                                            .start_session()
                                            .block_task()
                                            .await
                                        {
                                            let sid = new_session.session_id().to_string();
                                            if let Ok(mut guard) = cmd_sid.lock() {
                                                *guard = Some(sid.clone());
                                            }
                                            last_config_options =
                                                convert_config_options(response.config_options);
                                            last_commands = convert_available_commands(
                                                response.available_commands,
                                            );
                                            session = Some(new_session);
                                            let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                                session_id: sid,
                                                config_options: last_config_options.clone(),
                                                available_commands: last_commands.clone(),
                                            });
                                        }
                                    }
                                    let filter = list_filter_cwd.then_some(abs_cwd.as_path());
                                    fetch_session_list(
                                        &connection,
                                        filter,
                                        None,
                                        list_show_archived,
                                        capabilities.can_archive_session,
                                        &cmd_tx,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to archive session `{session_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::UnarchiveSession { session_id } => {
                            if !capabilities.can_archive_session {
                                let _ = cmd_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.archive support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            match connection
                                .send_request(UnarchiveSessionRequest::new(session_id.clone()))
                                .block_task()
                                .await
                            {
                                Ok(_) => {
                                    let _ = cmd_tx.try_send(AgentEvent::SessionArchived {
                                        session_id,
                                        archived: false,
                                    });
                                    let filter = list_filter_cwd.then_some(abs_cwd.as_path());
                                    fetch_session_list(
                                        &connection,
                                        filter,
                                        None,
                                        list_show_archived,
                                        capabilities.can_archive_session,
                                        &cmd_tx,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to unarchive session `{session_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::DeleteSession { session_id } => {
                            if !capabilities.can_delete_session {
                                let _ = cmd_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.delete support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            let deleting_active = session
                                .as_ref()
                                .is_some_and(|s| s.session_id().0.as_ref() == session_id.as_str());
                            if deleting_active && let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                                if let Ok(mut guard) = cmd_sid.lock() {
                                    *guard = None;
                                }
                            }
                            match connection
                                .send_request(DeleteSessionRequest::new(session_id.clone()))
                                .block_task()
                                .await
                            {
                                Ok(_) => {
                                    let _ = cmd_tx.try_send(AgentEvent::SessionDeleted {
                                        session_id: session_id.clone(),
                                    });
                                    // If we deleted the active session, open a fresh one so the user
                                    // stays ready to chat without manual reconnection.
                                    if deleting_active {
                                        if let Ok(SessionSetup {
                                            session: new_session,
                                            response,
                                            ..
                                        }) = connection
                                            .build_session_from(build_new_session_request(
                                                &abs_cwd,
                                                &last_setup,
                                                &capabilities,
                                                &cmd_mcp_bridge,
                                            ))
                                            .start_session()
                                            .block_task()
                                            .await
                                        {
                                            let sid = new_session.session_id().to_string();
                                            if let Ok(mut guard) = cmd_sid.lock() {
                                                *guard = Some(sid.clone());
                                            }
                                            last_config_options =
                                                convert_config_options(response.config_options);
                                            last_commands = convert_available_commands(
                                                response.available_commands,
                                            );
                                            session = Some(new_session);
                                            let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                                session_id: sid,
                                                config_options: last_config_options.clone(),
                                                available_commands: last_commands.clone(),
                                            });
                                        }
                                    }
                                    let filter = list_filter_cwd.then_some(abs_cwd.as_path());
                                    fetch_session_list(
                                        &connection,
                                        filter,
                                        None,
                                        list_show_archived,
                                        capabilities.can_archive_session,
                                        &cmd_tx,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                        "Failed to delete session `{session_id}`: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::SetConfigOption { config_id, value } => {
                            if let Some(active) = &session {
                                let wire_val = match value {
                                    ConfigOptionValueUi::Id(id) => SessionConfigOptionValue::id(id),
                                    ConfigOptionValueUi::Boolean(b) => {
                                        SessionConfigOptionValue::Boolean { value: b }
                                    }
                                };
                                match active
                                    .set_config_option(config_id, wire_val)
                                    .block_task()
                                    .await
                                {
                                    Ok(resp) => {
                                        last_config_options =
                                            convert_config_options(resp.config_options);
                                        let _ = cmd_tx.try_send(AgentEvent::ConfigOptionsUpdated(
                                            last_config_options.clone(),
                                        ));
                                    }
                                    Err(err) => {
                                        let _ = cmd_tx.try_send(AgentEvent::Error(format!(
                                            "Failed to update session option: {err}"
                                        )));
                                    }
                                }
                            }
                        }
                        AgentRequest::RespondPermission {
                            request_id,
                            decision,
                        } => {
                            if let Ok(mut guard) = cmd_perm_map.lock()
                                && let Some(tx) = guard.remove(&request_id)
                            {
                                let _ = tx.try_send(decision);
                            }
                        }
                        AgentRequest::RespondElicitation {
                            request_id,
                            decision,
                        } => {
                            if let Ok(mut guard) = cmd_elicit_map.lock()
                                && let Some(tx) = guard.remove(&request_id)
                            {
                                let _ = tx.try_send(decision);
                            }
                        }
                    },
                }
            };

            if let Ok(mut guard) = cmd_perm_map.lock() {
                for (_, tx) in guard.drain() {
                    let _ = tx.try_send(PermissionDecision::Cancelled);
                }
            }
            if let Ok(mut guard) = cmd_elicit_map.lock() {
                for (_, tx) in guard.drain() {
                    let _ = tx.try_send(ElicitationDecision::Cancel);
                }
            }

            if let Ok(mut slot) = exit_slot_inner.lock() {
                *slot = Some(exit);
            }
            Ok(())
        })
        .await;

    if let Ok(mut guard) = pending_permissions.lock() {
        for (_, tx) in guard.drain() {
            let _ = tx.try_send(PermissionDecision::Cancelled);
        }
    }
    if let Ok(mut guard) = pending_elicitations.lock() {
        for (_, tx) in guard.drain() {
            let _ = tx.try_send(ElicitationDecision::Cancel);
        }
    }
    mcp_bridge.shutdown_all();

    result.map_err(|e| anyhow::anyhow!("{e}"))?;

    let exit = exit_slot
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
        .unwrap_or(ConnectionExit::Disconnected);

    Ok(exit)
}

fn convert_mcp_servers(
    servers: &[McpServerConfig],
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
) -> Vec<McpServer> {
    let mut seen_names: HashSet<&str> = HashSet::new();
    servers
        .iter()
        .filter_map(|server| match server {
            McpServerConfig::Stdio {
                name,
                command,
                args,
                env,
            } => {
                let name = name.trim();
                if !capabilities.can_mcp_stdio
                    || name.is_empty()
                    || command.as_os_str().is_empty()
                    || !seen_names.insert(name)
                {
                    return None;
                }
                let abs_cmd = AbsolutePath::new(
                    std::fs::canonicalize(command).unwrap_or_else(|_| command.clone()),
                );
                let env_vars: Vec<EnvVariable> = env
                    .iter()
                    .map(|(k, v)| EnvVariable::new(k.clone(), v.clone()))
                    .collect();
                Some(McpServer::Stdio(
                    McpServerStdio::new(name.to_string(), abs_cmd)
                        .args(args.clone())
                        .env(env_vars),
                ))
            }
            McpServerConfig::Http { name, url, headers } => {
                let name = name.trim();
                let url = url.trim();
                if !capabilities.can_mcp_http
                    || name.is_empty()
                    || url.is_empty()
                    || !seen_names.insert(name)
                {
                    return None;
                }
                let http_headers: Vec<HttpHeader> = headers
                    .iter()
                    .map(|(k, v)| HttpHeader::new(k.clone(), v.clone()))
                    .collect();
                Some(McpServer::Http(
                    McpServerHttp::new(name.to_string(), url.to_string()).headers(http_headers),
                ))
            }
            McpServerConfig::Acp {
                name,
                command,
                args,
                env,
            } => {
                let name = name.trim();
                if !capabilities.can_mcp_acp
                    || name.is_empty()
                    || command.as_os_str().is_empty()
                    || !seen_names.insert(name)
                {
                    return None;
                }
                let acp_server = bridge.register_stdio_server(AcpMcpServerSpec {
                    name: name.to_string(),
                    command: command.clone(),
                    args: args.clone(),
                    env: env.clone(),
                });
                Some(McpServer::Acp(acp_server))
            }
        })
        .collect()
}

fn build_new_session_request(
    abs_cwd: &Path,
    setup: &SessionSetupOptions,
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
) -> NewSessionRequest {
    let mut req = NewSessionRequest::new(AbsolutePath::new(abs_cwd));
    if capabilities.can_additional_directories && !setup.additional_directories.is_empty() {
        let dirs: Vec<AbsolutePath> = setup
            .additional_directories
            .iter()
            .map(|p| AbsolutePath::new(std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
            .collect();
        req = req.additional_directories(dirs);
    }
    let mcp_servers = convert_mcp_servers(&setup.mcp_servers, capabilities, bridge);
    if !mcp_servers.is_empty() {
        req = req.mcp_servers(mcp_servers);
    }
    if capabilities.can_system_prompt
        && let Some(prompt) = setup.system_prompt.as_deref().map(str::trim)
        && !prompt.is_empty()
    {
        req = req.system_prompt(SystemPrompt::new(vec![ContentBlock::Text(
            TextContent::new(prompt.to_string()),
        )]));
    }
    req
}

fn build_resume_session_request(
    session_id: &str,
    resume_cwd: &Path,
    _cursor: Option<&str>,
    setup: &SessionSetupOptions,
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
) -> ResumeSessionRequest {
    // Note: `agent-client-protocol-schema` 1.22.0 `ReplayFrom` only defines `Start` and `Other`
    // (`unstable_session_cursors` adds `CursorUpdate` and `ForkSessionRequest::cursor_id`, not a
    // `ReplayFrom::Cursor` variant), so resume always falls back to `ReplayFrom::Start`.
    let mut req = ResumeSessionRequest::new(session_id.to_string(), AbsolutePath::new(resume_cwd))
        .replay_from(ReplayFrom::Start(ReplayFromStart::new()));
    if capabilities.can_additional_directories && !setup.additional_directories.is_empty() {
        let dirs: Vec<AbsolutePath> = setup
            .additional_directories
            .iter()
            .map(|p| AbsolutePath::new(std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
            .collect();
        req = req.additional_directories(dirs);
    }
    let mcp_servers = convert_mcp_servers(&setup.mcp_servers, capabilities, bridge);
    if !mcp_servers.is_empty() {
        req = req.mcp_servers(mcp_servers);
    }
    if capabilities.can_system_prompt
        && let Some(prompt) = setup.system_prompt.as_deref().map(str::trim)
        && !prompt.is_empty()
    {
        req = req.system_prompt(SystemPrompt::new(vec![ContentBlock::Text(
            TextContent::new(prompt.to_string()),
        )]));
    }
    req
}

fn build_fork_session_request(
    session_id: &str,
    fork_cwd: &Path,
    cursor_id: Option<&str>,
    setup: &SessionSetupOptions,
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
) -> ForkSessionRequest {
    let mut req = ForkSessionRequest::new(session_id.to_string(), AbsolutePath::new(fork_cwd));
    if let Some(cid) = cursor_id.map(str::trim).filter(|c| !c.is_empty()) {
        req = req.cursor_id(CursorId::new(cid.to_string()));
    }
    if capabilities.can_additional_directories && !setup.additional_directories.is_empty() {
        let dirs: Vec<AbsolutePath> = setup
            .additional_directories
            .iter()
            .map(|p| AbsolutePath::new(std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
            .collect();
        req = req.additional_directories(dirs);
    }
    let mcp_servers = convert_mcp_servers(&setup.mcp_servers, capabilities, bridge);
    if !mcp_servers.is_empty() {
        req = req.mcp_servers(mcp_servers);
    }
    if capabilities.can_system_prompt
        && let Some(prompt) = setup.system_prompt.as_deref().map(str::trim)
        && !prompt.is_empty()
    {
        req = req.system_prompt(SystemPrompt::new(vec![ContentBlock::Text(
            TextContent::new(prompt.to_string()),
        )]));
    }
    req
}

#[allow(clippy::too_many_arguments)]
async fn ensure_session_connected(
    connection: &ConnectionTo<Agent>,
    abs_cwd: &Path,
    setup: &SessionSetupOptions,
    session: &mut Option<ActiveSession<Agent>>,
    last_config_options: &mut Vec<ConfigOptionUi>,
    last_commands: &mut Vec<SlashCommandUi>,
    cmd_sid: &Arc<Mutex<Option<String>>>,
    cmd_tx: &Sender<AgentEvent>,
    agent_name: &str,
    agent_version: &Option<String>,
    auth_methods: &[AuthMethodUi],
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
    list_filter_cwd: bool,
    list_show_archived: bool,
) {
    if let Some(existing) = session.as_ref() {
        let _ = cmd_tx.try_send(AgentEvent::Connected {
            agent_name: agent_name.to_string(),
            agent_version: agent_version.clone(),
            session_id: existing.session_id().to_string(),
            config_options: last_config_options.clone(),
            available_commands: last_commands.clone(),
            auth_methods: auth_methods.to_vec(),
            capabilities: capabilities.clone(),
        });
        let filter = list_filter_cwd.then_some(abs_cwd);
        fetch_session_list(
            connection,
            filter,
            None,
            list_show_archived,
            capabilities.can_archive_session,
            cmd_tx,
        )
        .await;
        return;
    }

    match connection
        .build_session_from(build_new_session_request(
            abs_cwd,
            setup,
            capabilities,
            bridge,
        ))
        .start_session()
        .block_task()
        .await
    {
        Ok(SessionSetup {
            session: opened,
            response,
            ..
        }) => {
            let sid = opened.session_id().to_string();
            if let Ok(mut guard) = cmd_sid.lock() {
                *guard = Some(sid.clone());
            }
            *last_config_options = convert_config_options(response.config_options);
            *last_commands = convert_available_commands(response.available_commands);
            *session = Some(opened);
            let _ = cmd_tx.try_send(AgentEvent::Connected {
                agent_name: agent_name.to_string(),
                agent_version: agent_version.clone(),
                session_id: sid,
                config_options: last_config_options.clone(),
                available_commands: last_commands.clone(),
                auth_methods: auth_methods.to_vec(),
                capabilities: capabilities.clone(),
            });
            let filter = list_filter_cwd.then_some(abs_cwd);
            fetch_session_list(
                connection,
                filter,
                None,
                list_show_archived,
                capabilities.can_archive_session,
                cmd_tx,
            )
            .await;
        }
        Err(err) if err.code == ErrorCode::AuthRequired => {
            let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                agent_name: agent_name.to_string(),
                agent_version: agent_version.clone(),
                methods: auth_methods.to_vec(),
                message: Some(err.message),
            });
        }
        Err(err) => {
            let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                agent_name: agent_name.to_string(),
                agent_version: agent_version.clone(),
                methods: auth_methods.to_vec(),
                message: Some(format!("Failed to start session: {err}")),
            });
        }
    }
}

async fn fetch_session_list(
    connection: &ConnectionTo<Agent>,
    filter_cwd: Option<&Path>,
    cursor: Option<String>,
    show_archived: bool,
    can_archive: bool,
    cmd_tx: &Sender<AgentEvent>,
) {
    let append = cursor.is_some();
    let mut req = ListSessionsRequest::new();
    if let Some(dir) = filter_cwd {
        req = req.cwd(AbsolutePath::new(dir));
    }
    if let Some(tok) = cursor {
        req = req.cursor(SessionListCursor::new(tok));
    }
    if show_archived && can_archive {
        req = req.archived(SessionArchiveFilter::Include);
    }

    match connection.send_request(req).block_task().await {
        Ok(resp) => {
            let sessions = resp
                .sessions
                .into_iter()
                .map(convert_session_info)
                .collect();
            let next_cursor = resp.next_cursor.map(|c| c.0.to_string());
            let _ = cmd_tx.try_send(AgentEvent::SessionsListed {
                sessions,
                next_cursor,
                append,
            });
        }
        Err(err) => {
            // Some agents may not persist sessions or may return method-not-found;
            // log cleanly and keep the UI functional rather than interrupting the chat.
            tracing::debug!("ACP v2 session/list unavailable or failed: {err}");
        }
    }
}

fn convert_session_info(info: SessionInfo) -> SessionSummary {
    SessionSummary {
        session_id: info.session_id.to_string(),
        cwd: info.cwd.0,
        title: info.title,
        updated_at: info.updated_at,
        archived: info.archived.unwrap_or(false),
    }
}

/// Launch an interactive terminal window running the ACP `terminal` auth command.
pub fn spawn_terminal_auth(
    base_command: &str,
    extra_args: &[String],
    env: &[(String, String)],
    cwd: &Path,
) -> anyhow::Result<()> {
    let full_cmd = format_terminal_command(base_command, extra_args);

    #[cfg(target_os = "macos")]
    {
        let escaped = full_cmd.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
        Command::new("osascript")
            .args(["-e", &script])
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .spawn()?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let shell_cmd = format!(
            "{full_cmd}; echo; echo 'Authentication command finished. You can close this window and click Retry in ChatAI.'; read -r _"
        );
        let env_term = std::env::var("TERMINAL").ok();
        let candidates: Vec<(&str, Vec<&str>)> = [
            env_term.as_deref().map(|t| (t, vec!["-e", "sh", "-c"])),
            Some(("x-terminal-emulator", vec!["-e", "sh", "-c"])),
            Some(("ghostty", vec!["-e", "sh", "-c"])),
            Some(("kitty", vec!["sh", "-c"])),
            Some(("alacritty", vec!["-e", "sh", "-c"])),
            Some(("wezterm", vec!["start", "--", "sh", "-c"])),
            Some(("gnome-terminal", vec!["--", "sh", "-c"])),
            Some(("konsole", vec!["-e", "sh", "-c"])),
            Some(("xfce4-terminal", vec!["-e", "sh", "-c"])),
            Some(("xterm", vec!["-e", "sh", "-c"])),
        ]
        .into_iter()
        .flatten()
        .collect();

        for (bin, prefix) in candidates {
            let mut cmd = Command::new(bin);
            cmd.args(&prefix)
                .arg(&shell_cmd)
                .current_dir(cwd)
                .envs(env.iter().map(|(k, v)| (k, v)));
            if cmd.spawn().is_ok() {
                return Ok(());
            }
        }
        anyhow::bail!("No supported terminal emulator found. Copy and run the command manually.")
    }

    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", "start", "cmd", "/K", &full_cmd])
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .spawn()?;
        Ok(())
    }
}

fn format_terminal_command(base_command: &str, extra_args: &[String]) -> String {
    if extra_args.is_empty() {
        return base_command.to_string();
    }
    let quoted_args: Vec<String> = extra_args
        .iter()
        .map(|arg| {
            if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", arg.replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect();
    format!("{base_command} {}", quoted_args.join(" "))
}

fn convert_auth_methods(
    base_command: &str,
    extra_env: &[(String, String)],
    methods: Vec<AuthMethod>,
) -> Vec<AuthMethodUi> {
    methods
        .into_iter()
        .filter_map(|method| match method {
            AuthMethod::Agent(agent_method) => Some(AuthMethodUi {
                method_id: agent_method.method_id.to_string(),
                name: agent_method.name,
                description: agent_method.description,
                kind: AuthMethodKindUi::Agent,
            }),
            AuthMethod::Terminal(term_method) => {
                let display_command = format_terminal_command(base_command, &term_method.args);
                let mut env: Vec<(String, String)> = extra_env.to_vec();
                env.extend(term_method.env.into_iter().map(|e| (e.name, e.value)));
                Some(AuthMethodUi {
                    method_id: term_method.method_id.to_string(),
                    name: term_method.name,
                    description: term_method.description,
                    kind: AuthMethodKindUi::Terminal {
                        base_command: base_command.to_string(),
                        args: term_method.args,
                        env,
                        display_command,
                    },
                })
            }
            _ => None,
        })
        .collect()
}

fn handle_session_update(
    session_id: &str,
    update: SessionUpdate,
    event_tx: &Sender<AgentEvent>,
) {
    match update {
        SessionUpdate::UserMessageChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                let _ = event_tx.try_send(AgentEvent::UserMessageChunk {
                    message_id: chunk.message_id.to_string(),
                    text,
                });
            }
        }
        SessionUpdate::UserMessage(msg) => {
            let content = match msg.content {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(blocks) => {
                    FieldPatch::Set(content_blocks_to_markdown(&blocks))
                }
            };
            let _ = event_tx.try_send(AgentEvent::UserMessagePatch {
                message_id: msg.message_id.to_string(),
                content,
            });
        }
        SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
            ContentBlock::Image(image) => {
                let _ = event_tx.try_send(AgentEvent::AgentImageChunk {
                    message_id: chunk.message_id.to_string(),
                    mime_type: image.mime_type.to_string(),
                    data_base64: image.data,
                });
            }
            other => {
                if let Some(text) = content_block_to_markdown(&other) {
                    let _ = event_tx.try_send(AgentEvent::AgentMessageChunk {
                        message_id: chunk.message_id.to_string(),
                        text,
                    });
                }
            }
        },
        SessionUpdate::AgentMessage(msg) => {
            let message_id = msg.message_id.to_string();
            match msg.content {
                MaybeUndefined::Undefined => {
                    let _ = event_tx.try_send(AgentEvent::AgentMessagePatch {
                        message_id,
                        content: FieldPatch::Unchanged,
                    });
                }
                MaybeUndefined::Null => {
                    let _ = event_tx.try_send(AgentEvent::AgentMessagePatch {
                        message_id,
                        content: FieldPatch::Clear,
                    });
                }
                MaybeUndefined::Value(blocks) => {
                    let mut text_parts = Vec::new();
                    let mut images = Vec::new();
                    for block in blocks {
                        match block {
                            ContentBlock::Image(img) => images.push(img),
                            other => {
                                if let Some(t) = content_block_to_markdown(&other) {
                                    text_parts.push(t);
                                }
                            }
                        }
                    }
                    if !text_parts.is_empty() || images.is_empty() {
                        let _ = event_tx.try_send(AgentEvent::AgentMessagePatch {
                            message_id: message_id.clone(),
                            content: FieldPatch::Set(text_parts.join("")),
                        });
                    }
                    for img in images {
                        let _ = event_tx.try_send(AgentEvent::AgentImageChunk {
                            message_id: message_id.clone(),
                            mime_type: img.mime_type.to_string(),
                            data_base64: img.data,
                        });
                    }
                }
            }
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                let _ = event_tx.try_send(AgentEvent::AgentThoughtChunk {
                    message_id: chunk.message_id.to_string(),
                    text,
                });
            }
        }
        SessionUpdate::AgentThought(msg) => {
            let content = match msg.content {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(blocks) => {
                    FieldPatch::Set(content_blocks_to_markdown(&blocks))
                }
            };
            let _ = event_tx.try_send(AgentEvent::AgentThoughtPatch {
                message_id: msg.message_id.to_string(),
                content,
            });
        }
        SessionUpdate::ToolCallUpdate(tc) => {
            emit_tool_call_update(tc, event_tx);
        }
        SessionUpdate::ToolCallContentChunk(chunk) => {
            if let Some(block) = convert_tool_call_item(&chunk.content) {
                let _ = event_tx.try_send(AgentEvent::ToolCallContentChunk {
                    id: chunk.tool_call_id.to_string(),
                    block,
                });
            }
        }
        SessionUpdate::TerminalUpdate(upd) => {
            let command = match upd.command {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(c) => FieldPatch::Set(c),
            };
            let cwd = match upd.cwd {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(p) => FieldPatch::Set(p.0),
            };
            let output = match upd.output {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(o) => {
                    match base64::engine::general_purpose::STANDARD.decode(o.data.as_bytes()) {
                        Ok(bytes) => FieldPatch::Set(bytes),
                        Err(err) => {
                            tracing::warn!(
                                "Invalid base64 in terminal_update `{}`: {err}",
                                upd.terminal_id
                            );
                            FieldPatch::Unchanged
                        }
                    }
                }
            };
            let exit_status = match upd.exit_status {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(es) => FieldPatch::Set(TerminalExitInfo {
                    exit_code: es.exit_code,
                    signal: es.signal,
                }),
            };
            let size = match upd.size {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(sz) => FieldPatch::Set((sz.cols.get(), sz.rows.get())),
            };
            let cancellable = match upd.capabilities {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(caps) => FieldPatch::Set(caps.cancel.is_some()),
            };
            let _ = event_tx.try_send(AgentEvent::TerminalUpdated {
                terminal_id: upd.terminal_id.to_string(),
                command,
                cwd,
                output,
                exit_status,
                size,
                cancellable,
            });
        }
        SessionUpdate::TerminalOutputChunk(chunk) => {
            match base64::engine::general_purpose::STANDARD.decode(chunk.data.as_bytes()) {
                Ok(bytes) => {
                    let _ = event_tx.try_send(AgentEvent::TerminalOutputChunk {
                        terminal_id: chunk.terminal_id.to_string(),
                        bytes,
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        "Invalid base64 in terminal_output_chunk `{}`: {err}",
                        chunk.terminal_id
                    );
                }
            }
        }
        SessionUpdate::StateUpdate(state) => {
            let _ = event_tx.try_send(AgentEvent::SessionState(convert_state_update(state)));
        }
        SessionUpdate::SubagentUpdate(sub) => {
            let title = match sub.title {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(t) => FieldPatch::Set(t),
            };
            let description = match sub.description {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(d) => FieldPatch::Set(d),
            };
            let state = match sub.state {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(s) => FieldPatch::Set(convert_state_update(s)),
            };
            let cwd = match sub.cwd {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(p) => FieldPatch::Set(p.0),
            };
            let cancellable = match sub.capabilities {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Set(false),
                MaybeUndefined::Value(caps) => FieldPatch::Set(caps.cancel.is_some()),
            };
            let _ = event_tx.try_send(AgentEvent::SubagentUpdated {
                parent_session_id: session_id.to_string(),
                session_id: sub.session_id.0.to_string(),
                title,
                description,
                state,
                cwd,
                cancellable,
            });
        }
        SessionUpdate::SessionMessage(msg) => {
            let sender_session_id = match msg.sender_session_id {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(sid) => FieldPatch::Set(sid.0.to_string()),
            };
            let recipient_session_id = match msg.recipient_session_id {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(sid) => FieldPatch::Set(sid.0.to_string()),
            };
            let content = match msg.content {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(blocks) => {
                    let text = content_blocks_to_markdown(&blocks);
                    if text.is_empty() {
                        FieldPatch::Clear
                    } else {
                        FieldPatch::Set(text)
                    }
                }
            };
            let _ = event_tx.try_send(AgentEvent::SessionMessagePatch {
                message_id: msg.message_id.0.to_string(),
                sender_session_id,
                recipient_session_id,
                content,
            });
        }
        SessionUpdate::SessionMessageChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                let _ = event_tx.try_send(AgentEvent::SessionMessageChunk {
                    message_id: chunk.message_id.0.to_string(),
                    text,
                });
            }
        }
        SessionUpdate::CompactionUpdate(comp) => {
            let status = match comp.status {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Set("in_progress".to_string()),
                MaybeUndefined::Value(s) => FieldPatch::Set(format_compaction_status(s)),
            };
            let summary = match comp.summary {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(blocks) => {
                    let text = content_blocks_to_markdown(&blocks);
                    if text.is_empty() {
                        FieldPatch::Clear
                    } else {
                        FieldPatch::Set(text)
                    }
                }
            };
            let error = match comp.error {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(e) => FieldPatch::Set(e),
            };
            let _ = event_tx.try_send(AgentEvent::CompactionUpdate {
                id: comp.compaction_id.to_string(),
                status,
                summary,
                error,
            });
        }
        SessionUpdate::CompactionSummaryChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                let _ = event_tx.try_send(AgentEvent::CompactionSummaryChunk {
                    id: chunk.compaction_id.to_string(),
                    text,
                });
            }
        }
        SessionUpdate::ConfigOptionUpdate(cfg_update) => {
            let _ = event_tx.try_send(AgentEvent::ConfigOptionsUpdated(convert_config_options(
                cfg_update.config_options,
            )));
        }
        SessionUpdate::AvailableCommandsUpdate(cmds_update) => {
            let _ = event_tx.try_send(AgentEvent::AvailableCommandsUpdated(
                convert_available_commands(cmds_update.available_commands),
            ));
        }
        SessionUpdate::SessionInfoUpdate(info) => {
            let title = match info.title {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(t) => FieldPatch::Set(t),
            };
            let updated_at = match info.updated_at {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(ts) => FieldPatch::Set(ts),
            };
            let _ = event_tx.try_send(AgentEvent::SessionInfoUpdated {
                session_id: session_id.to_string(),
                title,
                updated_at,
            });
        }
        SessionUpdate::UsageUpdate(usage) => {
            let cost = match usage.cost {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(c) => FieldPatch::Set(CostInfo {
                    amount: c.amount,
                    currency: c.currency,
                }),
            };
            let _ = event_tx.try_send(AgentEvent::UsageUpdated {
                used: usage.used,
                size: usage.size,
                cost,
            });
        }
        SessionUpdate::PlanUpdate(plan_update) => {
            if let Some(snapshot) = convert_plan_update(plan_update.plan) {
                let _ = event_tx.try_send(AgentEvent::PlanUpdated(snapshot));
            }
        }
        SessionUpdate::PlanRemoved(removed) => {
            let _ = event_tx.try_send(AgentEvent::PlanRemoved {
                plan_id: removed.plan_id.to_string(),
            });
        }
        SessionUpdate::ReplayComplete(_) => {
            let _ = event_tx.try_send(AgentEvent::ReplayComplete);
        }
        SessionUpdate::PromptSuggestionsUpdate(upd) => {
            let suggestions = upd
                .suggestions
                .into_iter()
                .filter_map(|suggestion| {
                    let text = content_blocks_to_markdown(&suggestion.prompt);
                    let trimmed = text.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                })
                .collect();
            let _ = event_tx.try_send(AgentEvent::PromptSuggestionsUpdated(suggestions));
        }
        SessionUpdate::CursorUpdate(upd) => {
            let _ = event_tx.try_send(AgentEvent::CursorUpdated {
                session_id: session_id.to_string(),
                cursor: Some(upd.cursor_id.to_string()),
            });
        }
        SessionUpdate::Notice(notice) => {
            let text = match notice.description {
                Some(desc) if !desc.trim().is_empty() => format!("{}: {desc}", notice.title),
                _ => notice.title,
            };
            let _ = event_tx.try_send(AgentEvent::Notice(text));
        }
        other => {
            tracing::debug!("Ignoring unhandled ACP v2 session update: {other:?}");
        }
    }
}

fn register_announced_subagents(update: &SessionUpdate, subagents: &mut HashSet<String>) {
    match update {
        SessionUpdate::SubagentUpdate(sub) => {
            subagents.insert(sub.session_id.0.to_string());
        }
        SessionUpdate::ToolCallUpdate(tc) => {
            if let MaybeUndefined::Value(blocks) = &tc.content {
                for block in blocks {
                    if let ToolCallContent::Session(session_ref) = block {
                        subagents.insert(session_ref.session_id.to_string());
                    }
                }
            }
        }
        SessionUpdate::ToolCallContentChunk(chunk) => {
            if let ToolCallContent::Session(session_ref) = &chunk.content {
                subagents.insert(session_ref.session_id.to_string());
            }
        }
        _ => {}
    }
}

fn convert_state_update(state: StateUpdate) -> SessionActivity {
    match state {
        StateUpdate::Idle(idle) => SessionActivity::Idle {
            stop_reason: idle.stop_reason.map(|r| format!("{r:?}")),
        },
        StateUpdate::RequiresAction(_) => SessionActivity::RequiresAction,
        StateUpdate::Running(_) | StateUpdate::Unknown(_) => SessionActivity::Running,
        _ => SessionActivity::Running,
    }
}

fn convert_available_commands(commands: Vec<AvailableCommand>) -> Vec<SlashCommandUi> {
    commands
        .into_iter()
        .filter_map(|cmd| match cmd {
            AvailableCommand::Command(c) => {
                let input_hint = match c.input {
                    Some(AvailableCommandInput::Text(t)) => Some(t.hint),
                    _ => None,
                };
                Some(SlashCommandUi {
                    name: c.name,
                    description: c.description,
                    input_hint,
                    is_skill: false,
                    path: None,
                })
            }
            AvailableCommand::Skill(s) => Some(SlashCommandUi {
                name: s.name,
                description: s.description,
                input_hint: None,
                is_skill: true,
                path: s.path.map(|p| p.0),
            }),
            _ => None,
        })
        .collect()
}

fn convert_plan_update(plan: PlanUpdateContent) -> Option<PlanSnapshot> {
    match plan {
        PlanUpdateContent::Items(items) => Some(PlanSnapshot {
            plan_id: items.plan_id.to_string(),
            content: PlanContentUi::Items(
                items
                    .entries
                    .into_iter()
                    .map(|e| PlanItemUi {
                        content: e.content,
                        priority: match e.priority {
                            PlanEntryPriority::High => "high".to_string(),
                            PlanEntryPriority::Medium => "medium".to_string(),
                            PlanEntryPriority::Low => "low".to_string(),
                            PlanEntryPriority::Other(s) => s,
                            other => format!("{other:?}").to_lowercase(),
                        },
                        status: match e.status {
                            PlanEntryStatus::Pending => PlanItemStatus::Pending,
                            PlanEntryStatus::InProgress => PlanItemStatus::InProgress,
                            PlanEntryStatus::Completed => PlanItemStatus::Completed,
                            PlanEntryStatus::Cancelled => PlanItemStatus::Cancelled,
                            PlanEntryStatus::Other(s) => PlanItemStatus::Other(s),
                            other => PlanItemStatus::Other(format!("{other:?}").to_lowercase()),
                        },
                    })
                    .collect(),
            ),
        }),
        PlanUpdateContent::Markdown(md) => Some(PlanSnapshot {
            plan_id: md.plan_id.to_string(),
            content: PlanContentUi::Markdown {
                content: md.content,
                path: md.path.map(|p| p.0),
            },
        }),
        _ => None,
    }
}

fn format_compaction_status(status: CompactionStatus) -> String {
    match status {
        CompactionStatus::InProgress => "in_progress".to_string(),
        CompactionStatus::Completed => "completed".to_string(),
        CompactionStatus::Failed => "failed".to_string(),
        CompactionStatus::Cancelled => "cancelled".to_string(),
        CompactionStatus::Other(s) => s,
        other => format!("{other:?}").to_lowercase(),
    }
}

fn format_tool_kind(kind: ToolKind) -> String {
    match kind {
        ToolKind::Read => "read".to_string(),
        ToolKind::Edit => "edit".to_string(),
        ToolKind::Delete => "delete".to_string(),
        ToolKind::Move => "move".to_string(),
        ToolKind::Search => "search".to_string(),
        ToolKind::Execute => "execute".to_string(),
        ToolKind::Think => "think".to_string(),
        ToolKind::Fetch => "fetch".to_string(),
        ToolKind::SwitchMode => "switch_mode".to_string(),
        ToolKind::Other => "other".to_string(),
        other => format!("{other:?}").to_lowercase(),
    }
}

fn format_json_value(val: serde_json::Value) -> Option<String> {
    if val.is_null() {
        return None;
    }
    serde_json::to_string_pretty(&val).ok()
}

fn emit_tool_call_update(tc: ToolCallUpdate, event_tx: &Sender<AgentEvent>) {
    let title = match tc.title {
        MaybeUndefined::Value(t) => FieldPatch::Set(t),
        MaybeUndefined::Null => match tc.name {
            MaybeUndefined::Value(n) => FieldPatch::Set(n),
            _ => FieldPatch::Clear,
        },
        MaybeUndefined::Undefined => match tc.name {
            MaybeUndefined::Value(n) => FieldPatch::Set(n),
            _ => FieldPatch::Unchanged,
        },
    };
    let kind = match tc.kind {
        MaybeUndefined::Value(k) => FieldPatch::Set(format_tool_kind(k)),
        MaybeUndefined::Null => FieldPatch::Clear,
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let status = match tc.status {
        MaybeUndefined::Value(s) => FieldPatch::Set(format_tool_status(s)),
        MaybeUndefined::Null => FieldPatch::Set("pending".to_string()),
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let blocks = match tc.content {
        MaybeUndefined::Value(items) => {
            let converted = convert_tool_call_content(&items);
            if converted.is_empty() {
                FieldPatch::Clear
            } else {
                FieldPatch::Set(converted)
            }
        }
        MaybeUndefined::Null => FieldPatch::Clear,
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let locations = match tc.locations {
        MaybeUndefined::Value(locs) => FieldPatch::Set(
            locs.into_iter()
                .map(|loc| ToolCallLocationUi {
                    path: loc.path.0,
                    line: loc.line.map(|l| l.get()),
                })
                .collect(),
        ),
        MaybeUndefined::Null => FieldPatch::Clear,
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let raw_input = match tc.raw_input {
        MaybeUndefined::Value(v) => match format_json_value(v) {
            Some(s) => FieldPatch::Set(s),
            None => FieldPatch::Clear,
        },
        MaybeUndefined::Null => FieldPatch::Clear,
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let raw_output = match tc.raw_output {
        MaybeUndefined::Value(v) => match format_json_value(v) {
            Some(s) => FieldPatch::Set(s),
            None => FieldPatch::Clear,
        },
        MaybeUndefined::Null => FieldPatch::Clear,
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let cancellable = match tc.capabilities {
        MaybeUndefined::Value(caps) => FieldPatch::Set(caps.cancel.is_some()),
        MaybeUndefined::Null => FieldPatch::Set(false),
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };

    let _ = event_tx.try_send(AgentEvent::ToolCallUpdate {
        id: tc.tool_call_id.to_string(),
        title,
        kind,
        status,
        blocks,
        locations,
        raw_input,
        raw_output,
        cancellable,
    });
}

fn content_blocks_to_markdown(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(content_block_to_markdown)
        .collect::<Vec<_>>()
        .join("")
}

fn content_block_to_markdown(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::Image(image) => Some(format!("[image: {}]", image.mime_type)),
        ContentBlock::Audio(audio) => Some(format!("[audio: {}]", audio.mime_type)),
        ContentBlock::ResourceLink(link) => Some(format!(
            "[{}]({})",
            link.title.as_deref().unwrap_or(&link.name),
            link.uri
        )),
        ContentBlock::Resource(res) => match &res.resource {
            EmbeddedResourceResource::TextResourceContents(txt) => Some(txt.text.clone()),
            _ => Some("[embedded resource]".to_string()),
        },
        ContentBlock::Skill(skill) => Some(format!("[skill: {}]", skill.name)),
        _ => None,
    }
}

fn convert_tool_call_item(item: &ToolCallContent) -> Option<ToolCallBlock> {
    match item {
        ToolCallContent::Content(content) => content_block_to_markdown(&content.content)
            .filter(|t| !t.trim().is_empty())
            .map(ToolCallBlock::Text),
        ToolCallContent::Diff(diff) => Some(ToolCallBlock::Diff {
            patch: diff.patch.as_ref().map(|p| p.text.clone()),
            changed_files: diff.changes.len(),
        }),
        ToolCallContent::Terminal(term) => Some(ToolCallBlock::Terminal {
            terminal_id: term.terminal_id.to_string(),
        }),
        ToolCallContent::Session(session_ref) => Some(ToolCallBlock::SubagentSession {
            session_id: session_ref.session_id.to_string(),
        }),
        _ => None,
    }
}

fn convert_tool_call_content(items: &[ToolCallContent]) -> Vec<ToolCallBlock> {
    items.iter().filter_map(convert_tool_call_item).collect()
}

fn format_tool_status(status: ToolCallStatus) -> String {
    match status {
        ToolCallStatus::Pending => "pending".to_string(),
        ToolCallStatus::InProgress => "running".to_string(),
        ToolCallStatus::Paused => "paused".to_string(),
        ToolCallStatus::Completed => "completed".to_string(),
        ToolCallStatus::Failed => "failed".to_string(),
        ToolCallStatus::Cancelled => "cancelled".to_string(),
        ToolCallStatus::Other(s) => s,
        other => format!("{other:?}").to_lowercase(),
    }
}

fn convert_config_options(options: Vec<SessionConfigOption>) -> Vec<ConfigOptionUi> {
    let mut converted: Vec<(bool, ConfigOptionUi)> = options
        .into_iter()
        .filter_map(|opt| {
            let is_model = matches!(opt.category, Some(SessionConfigOptionCategory::Model));
            let kind = match opt.kind {
                SessionConfigKind::Select(select) => {
                    let flat_options = match select.options {
                        SessionConfigSelectOptions::Ungrouped(items) => items
                            .into_iter()
                            .map(|item| ConfigSelectOption {
                                value: item.value.to_string(),
                                name: item.name,
                            })
                            .collect(),
                        SessionConfigSelectOptions::Grouped(groups) => groups
                            .into_iter()
                            .flat_map(|group| {
                                let group_name = group.name;
                                group.options.into_iter().map(move |item| ConfigSelectOption {
                                    value: item.value.to_string(),
                                    name: format!("{group_name} / {}", item.name),
                                })
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    Some(ConfigOptionKindUi::Select {
                        current_value: select.current_value.to_string(),
                        options: flat_options,
                    })
                }
                SessionConfigKind::Boolean(b) => Some(ConfigOptionKindUi::Boolean {
                    current_value: b.current_value,
                }),
                _ => None,
            }?;
            Some((
                is_model,
                ConfigOptionUi {
                    id: opt.config_id.to_string(),
                    name: opt.name,
                    description: opt.description,
                    kind,
                },
            ))
        })
        .collect();

    // Place model selector first while preserving relative order for remaining options.
    converted.sort_by_key(|(is_model, _)| !*is_model);
    converted.into_iter().map(|(_, opt)| opt).collect()
}

fn convert_elicitation_request(
    request_id: u64,
    request: &CreateElicitationRequest,
) -> Option<PendingElicitation> {
    let mode = match &request.mode {
        ElicitationMode::Form(form) => {
            let required_set: std::collections::HashSet<&str> = form
                .requested_schema
                .required
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(String::as_str)
                .collect();

            let mut fields = Vec::new();
            for (name, prop) in &form.requested_schema.properties {
                let required = required_set.contains(name.as_str());
                let field = match prop {
                    ElicitationPropertySchema::String(s) => {
                        let label = s.title.clone().unwrap_or_else(|| name.clone());
                        let kind = if let Some(one_of) = &s.one_of {
                            ElicitationFieldKind::SingleSelect {
                                options: one_of
                                    .iter()
                                    .map(|opt| ElicitationChoice {
                                        value: opt.value.clone(),
                                        label: opt.title.clone(),
                                        description: opt.description.clone(),
                                    })
                                    .collect(),
                                default: s.default.clone(),
                            }
                        } else if let Some(enum_values) = &s.enum_values {
                            ElicitationFieldKind::SingleSelect {
                                options: enum_values
                                    .iter()
                                    .map(|v| ElicitationChoice {
                                        value: v.clone(),
                                        label: v.clone(),
                                        description: None,
                                    })
                                    .collect(),
                                default: s.default.clone(),
                            }
                        } else {
                            ElicitationFieldKind::Text {
                                default: s.default.clone(),
                            }
                        };
                        Some(ElicitationField {
                            name: name.clone(),
                            label,
                            description: s.description.clone(),
                            required,
                            kind,
                        })
                    }
                    ElicitationPropertySchema::Boolean(b) => Some(ElicitationField {
                        name: name.clone(),
                        label: b.title.clone().unwrap_or_else(|| name.clone()),
                        description: b.description.clone(),
                        required,
                        kind: ElicitationFieldKind::Boolean { default: b.default },
                    }),
                    ElicitationPropertySchema::Integer(i) => Some(ElicitationField {
                        name: name.clone(),
                        label: i.title.clone().unwrap_or_else(|| name.clone()),
                        description: i.description.clone(),
                        required,
                        kind: ElicitationFieldKind::Integer { default: i.default },
                    }),
                    ElicitationPropertySchema::Number(n) => Some(ElicitationField {
                        name: name.clone(),
                        label: n.title.clone().unwrap_or_else(|| name.clone()),
                        description: n.description.clone(),
                        required,
                        kind: ElicitationFieldKind::Number { default: n.default },
                    }),
                    ElicitationPropertySchema::Array(arr) => {
                        let options = match &arr.items {
                            MultiSelectItems::String(s) => s
                                .values
                                .iter()
                                .map(|v| ElicitationChoice {
                                    value: v.clone(),
                                    label: v.clone(),
                                    description: None,
                                })
                                .collect(),
                            MultiSelectItems::Titled(t) => t
                                .options
                                .iter()
                                .map(|opt| ElicitationChoice {
                                    value: opt.value.clone(),
                                    label: opt.title.clone(),
                                    description: opt.description.clone(),
                                })
                                .collect(),
                            _ => Vec::new(),
                        };
                        if options.is_empty() {
                            None
                        } else {
                            Some(ElicitationField {
                                name: name.clone(),
                                label: arr.title.clone().unwrap_or_else(|| name.clone()),
                                description: arr.description.clone(),
                                required,
                                kind: ElicitationFieldKind::MultiSelect {
                                    options,
                                    defaults: arr.default.clone().unwrap_or_default(),
                                },
                            })
                        }
                    }
                    _ => None,
                };
                if let Some(f) = field {
                    fields.push(f);
                }
            }

            ElicitationModeUi::Form {
                title: form.requested_schema.title.clone(),
                description: form.requested_schema.description.clone(),
                fields,
            }
        }
        ElicitationMode::Url(url_mode) => ElicitationModeUi::Url {
            url: url_mode.url.clone(),
            elicitation_id: url_mode.elicitation_id.0.to_string(),
        },
        _ => return None,
    };

    Some(PendingElicitation {
        request_id,
        message: request.message.clone(),
        mode,
    })
}

fn elicitation_decision_to_response(decision: ElicitationDecision) -> CreateElicitationResponse {
    let action = match decision {
        ElicitationDecision::Accept(values) => {
            if values.is_empty() {
                ElicitationAction::Accept(ElicitationAcceptAction::new())
            } else {
                let map = values
                    .into_iter()
                    .map(|(k, v)| {
                        let wire = match v {
                            ElicitationValue::String(s) => ElicitationContentValue::String(s),
                            ElicitationValue::Integer(i) => ElicitationContentValue::Integer(i),
                            ElicitationValue::Number(n) => ElicitationContentValue::Number(n),
                            ElicitationValue::Boolean(b) => ElicitationContentValue::Boolean(b),
                            ElicitationValue::StringArray(a) => {
                                ElicitationContentValue::StringArray(a)
                            }
                        };
                        (k, wire)
                    })
                    .collect();
                ElicitationAction::Accept(ElicitationAcceptAction::new().content(Some(map)))
            }
        }
        ElicitationDecision::Decline => ElicitationAction::Decline,
        ElicitationDecision::Cancel => ElicitationAction::Cancel,
    };
    CreateElicitationResponse::new(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v2::schema::{
        AgentMessage, AuthMethodAgent, AuthMethodTerminal, ContentChunk, IdleStateUpdate,
        MessageId, RunningStateUpdate, StopReason, ToolCallId,
    };

    #[test]
    fn test_v2_session_updates_map_to_events() {
        let (tx, rx) = async_channel::unbounded();

        handle_session_update(
            "s1",
            SessionUpdate::StateUpdate(StateUpdate::Running(RunningStateUpdate::new())),
            &tx,
        );
        handle_session_update(
            "s1",
            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new("Hello ")),
                MessageId::new("m1"),
            )),
            &tx,
        );
        handle_session_update(
            "s1",
            SessionUpdate::AgentMessage(
                AgentMessage::new(MessageId::new("m1"))
                    .content(vec![ContentBlock::Text(TextContent::new("Hello world"))]),
            ),
            &tx,
        );
        handle_session_update(
            "s1",
            SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new(ToolCallId::new("tc1"))
                    .title("Read file")
                    .status(ToolCallStatus::InProgress),
            ),
            &tx,
        );
        handle_session_update(
            "s1",
            SessionUpdate::StateUpdate(StateUpdate::Idle(
                IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
            )),
            &tx,
        );

        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::SessionState(SessionActivity::Running)
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::AgentMessageChunk { message_id, text } if message_id == "m1" && text == "Hello "
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::AgentMessagePatch {
                message_id,
                content: FieldPatch::Set(text)
            } if message_id == "m1" && text == "Hello world"
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::ToolCallUpdate {
                id,
                title: FieldPatch::Set(title),
                status: FieldPatch::Set(status),
                ..
            } if id == "tc1" && title == "Read file" && status == "running"
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::SessionState(SessionActivity::Idle {
                stop_reason: Some(_)
            })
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
        let ElicitationModeUi::Form { title, fields, .. } = pending.mode else {
            panic!("expected form mode");
        };
        assert_eq!(title.as_deref(), Some("Deploy Settings"));
        assert_eq!(fields.len(), 2);
        assert!(fields[0].required);
        assert!(matches!(
            fields[0].kind,
            ElicitationFieldKind::SingleSelect { .. }
        ));
        assert!(matches!(
            fields[1].kind,
            ElicitationFieldKind::Boolean { default: Some(true) }
        ));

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

        let resp = elicitation_decision_to_response(ElicitationDecision::Accept(vec![
            ("env".into(), ElicitationValue::String("prod".into())),
            ("dry_run".into(), ElicitationValue::Boolean(false)),
        ]));
        assert!(matches!(resp.action, ElicitationAction::Accept(_)));
    }

    #[test]
    fn test_end_to_end_v2_sessions_list_prompt_resume_delete() {
        use agent_client_protocol::Channel;
        use agent_client_protocol::v2::schema::{
            AgentCapabilities, AgentMessage, CancelToolCallResponse, CloseSessionRequest,
            CloseSessionResponse, Command, CompactionId, CompactionSummaryChunk, CompactionUpdate,
            Cost, DeleteSessionResponse, ElicitationId, IdleStateUpdate, InitializeResponse,
            ListSessionsResponse, MessageId, NewSessionRequest, NewSessionResponse, PlanEntry,
            PlanId, PlanUpdate, PromptCapabilities, PromptRequest, PromptResponse, ReplayComplete,
            ResumeSessionResponse, RunningStateUpdate, SessionCapabilities, SessionConfigBoolean,
            SessionConfigId, SessionDeleteCapabilities, SessionId, SessionInfoUpdate,
            SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason,
            TextCommandInput, UsageUpdate, UserMessage,
        };
        use crate::thread::{AcpThread, SessionListState, ThreadEntry};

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
                                Command::new("review", "Review active diff")
                                    .input(AvailableCommandInput::Text(TextCommandInput::new(
                                        "target",
                                    ))),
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
                            let enabled = matches!(
                                req.value,
                                SessionConfigOptionValue::Boolean { value: true }
                            );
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
                                    UsageUpdate::new(4096, 128_000)
                                        .cost(Cost::new(0.0125, "USD")),
                                ),
                            ));
                            let _ = cx.send_notification(UpdateSessionNotification::new(
                                sid.clone(),
                                SessionUpdate::PlanUpdate(PlanUpdate::new(
                                    PlanUpdateContent::items(
                                        PlanId::new("plan-1"),
                                        vec![PlanEntry::new(
                                            "Verify ACP v2",
                                            PlanEntryPriority::High,
                                            PlanEntryStatus::Completed,
                                        )],
                                    ),
                                )),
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
                                    UserMessage::new(MessageId::new("u-hist-1"))
                                        .content(vec![ContentBlock::Text(TextContent::new(
                                            "Previous user prompt",
                                        ))]),
                                ),
                            ));
                            let _ = cx.send_notification(UpdateSessionNotification::new(
                                sid.clone(),
                                SessionUpdate::AgentMessage(
                                    AgentMessage::new(MessageId::new("a-hist-1"))
                                        .content(vec![ContentBlock::Text(TextContent::new(
                                            "Previous agent answer",
                                        ))]),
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
                    tool_call_id: "tc-live".into(),
                })
                .await
                .unwrap();

            // 3. Send prompt -> verify reconciled user message, assistant text, usage, plan, compaction, title
            thread.push_user_message("Ping", vec![]);
            req_tx
                .send(AgentRequest::Prompt {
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
                    &ev,
                    AgentEvent::ElicitationCompleted { elicitation_id } if elicitation_id == "e-url-1"
                ) {
                    saw_elicit_complete = true;
                }
                let done = matches!(
                    ev,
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
        use agent_client_protocol::Channel;
        use agent_client_protocol::v2::schema::{
            AgentCapabilities, CloseSessionRequest, CloseSessionResponse, InitializeResponse,
            ListSessionsResponse, NewSessionResponse, PermissionOption, PermissionOptionId,
            PromptCapabilities, PromptRequest, PromptResponse, SessionAdditionalDirectoriesCapabilities,
            SessionCapabilities, SessionId, SessionSystemPromptCapabilities,
        };
        use crate::thread::AcpThread;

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
                            if !req.additional_directories.is_empty() && req.system_prompt.is_some()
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
                additional_directories: vec![abs_cwd.clone()],
                system_prompt: Some("Be concise.".to_string()),
                mcp_servers: Vec::new(),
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
            assert!(*saw_setup.lock().unwrap(), "setup options should reach agent");
            assert!(thread.capabilities().can_additional_directories);
            assert!(thread.capabilities().can_system_prompt);

            req_tx
                .send(AgentRequest::Prompt {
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
                match &ev {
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
        assert!(
            convert_mcp_servers(&configs, &SessionCapabilitiesInfo::default(), &bridge).is_empty()
        );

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
        let (tx, rx) = async_channel::unbounded();
        handle_session_update(
            "s-1",
            SessionUpdate::PromptSuggestionsUpdate(PromptSuggestionsUpdate::new(vec![
                PromptSuggestion::new(vec![ContentBlock::Text(TextContent::new(
                    "Run cargo test",
                ))]),
                PromptSuggestion::new(vec![ContentBlock::Text(TextContent::new("   "))]),
            ])),
            &tx,
        );
        handle_session_update(
            "s-1",
            SessionUpdate::CursorUpdate(CursorUpdate::new("cur-42")),
            &tx,
        );

        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::PromptSuggestionsUpdated(ref items) if items == &vec!["Run cargo test".to_string()]
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::CursorUpdated {
                ref session_id,
                cursor: Some(ref cur)
            } if session_id == "s-1" && cur == "cur-42"
        ));
    }

    #[test]
    fn test_end_to_end_unstable_extensions_and_mcp_servers() {
        use std::collections::BTreeMap;

        use agent_client_protocol::Channel;
        use agent_client_protocol::v2::schema::{
            AgentCapabilities, ArchiveSessionResponse, CloseSessionRequest, CloseSessionResponse,
            CursorUpdate, ForkSessionResponse, IdleStateUpdate, InitializeResponse,
            ListSessionsResponse, McpCapabilities, McpHttpCapabilities, McpStdioCapabilities,
            NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse,
            PromptSuggestion, PromptSuggestionsUpdate, SessionArchiveCapabilities,
            SessionCapabilities, SessionForkCapabilities, SessionId, SessionTitleCapabilities,
            SetSessionTitleResponse, StopReason, UnarchiveSessionResponse,
        };
        use crate::thread::{AcpThread, SessionListState};

        smol::block_on(async {
            let (client_ch, agent_ch) = Channel::duplex();
            let cwd = std::env::current_dir().unwrap();
            let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

            let saw_prompt_suggestions_cap = Arc::new(Mutex::new(false));
            let saw_new_mcp = Arc::new(Mutex::new(0usize));
            let saw_fork_cursor = Arc::new(Mutex::new(None::<String>));
            let saw_fork_mcp = Arc::new(Mutex::new(0usize));
            let sessions_store: Arc<Mutex<Vec<SessionInfo>>> = Arc::new(Mutex::new(vec![
                SessionInfo::new(SessionId::new("s-old"), AbsolutePath::new(&abs_cwd))
                    .title("Old Session")
                    .archived(false),
            ]));

            let cap_flag = saw_prompt_suggestions_cap.clone();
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
                            responder.respond(PromptResponse::new("u-1"))?;
                            let _ = cx.send_notification(UpdateSessionNotification::new(
                                sid.clone(),
                                SessionUpdate::CursorUpdate(CursorUpdate::new("cur-turn-1")),
                            ));
                            let _ = cx.send_notification(UpdateSessionNotification::new(
                                sid.clone(),
                                SessionUpdate::PromptSuggestionsUpdate(
                                    PromptSuggestionsUpdate::new(vec![PromptSuggestion::new(vec![
                                        ContentBlock::Text(TextContent::new("Add docs")),
                                    ])]),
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
                            *fork_cursor_slot.lock().unwrap() =
                                req.cursor_id.map(|c| c.to_string());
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
                additional_directories: vec![],
                system_prompt: None,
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
            assert_eq!(*saw_new_mcp.lock().unwrap(), 2);

            // 2. Prompt -> receive CursorUpdate + PromptSuggestionsUpdate
            req_tx
                .send(AgentRequest::Prompt {
                    content: "Hello".into(),
                    files: vec![],
                    skills: vec![],
                })
                .await
                .unwrap();
            loop {
                let ev = ev_rx.recv().await.unwrap();
                let done = matches!(
                    ev,
                    AgentEvent::SessionState(SessionActivity::Idle { .. })
                );
                thread.apply_event(&ev);
                if done {
                    break;
                }
            }
            assert_eq!(thread.replay_cursor(), Some("cur-turn-1"));
            assert_eq!(thread.prompt_suggestions(), &["Add docs".to_string()]);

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
                            let snap_b64 = base64::engine::general_purpose::STANDARD
                                .encode(b"cancelled output\n");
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
                    content: "run tests".into(),
                    files: vec![],
                    skills: vec![],
                })
                .await
                .unwrap();

            let mut saw_chunk = false;
            while !saw_chunk {
                let ev = ev_rx.recv().await.unwrap();
                if matches!(ev, AgentEvent::TerminalOutputChunk { .. }) {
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
                    terminal_id: "term-42".into(),
                })
                .await
                .unwrap();
            loop {
                let ev = ev_rx.recv().await.unwrap();
                let exited = matches!(
                    &ev,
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

            assert_eq!(cancelled_term_id.lock().unwrap().as_deref(), Some("term-42"));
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
            NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest,
            PromptResponse, PromptSkillCapabilities, SessionCapabilities, SessionId, SessionUpdate,
            Skill, StateUpdate, StopReason,
        };
        use agent_client_protocol::{Agent, Channel, Client};
        use serde_json::json;

        smol::block_on(async {
            let (client_transport, agent_transport) = Channel::duplex();
            let (req_tx, req_rx) = async_channel::unbounded::<AgentRequest>();
            let (ev_tx, ev_rx) = async_channel::unbounded::<AgentEvent>();

            let bridge = McpAcpBridge::new();
            let in_proc_server = bridge.register_in_process("inproc-tools", |req| {
                match req.method.as_str() {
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
                }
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
                                        PromptCapabilities::new()
                                            .skill(PromptSkillCapabilities::new()),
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
                additional_directories: vec![],
                system_prompt: None,
                mcp_servers: vec![McpServerConfig::Acp {
                    name: "stdio-tunnel".into(),
                    command: PathBuf::from("/usr/bin/mcp-stdio"),
                    args: vec![],
                    env: BTreeMap::new(),
                }],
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
                    ev,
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
            assert!(*mcp_list_ok.lock().unwrap(), "tools/list should succeed over ACP");
            assert!(*mcp_err_ok.lock().unwrap(), "tools/broken should return MCP error over ACP");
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
            ListSessionsResponse, NewSessionRequest, NewSessionResponse, PromptRequest,
            PromptResponse, RunningStateUpdate, SessionCancelCapabilities, SessionCapabilities,
            SessionId, SessionMessage, SessionMessageChunk, SessionReference, SessionUpdate,
            StateUpdate, StopReason, SubagentSessionCapabilities, SubagentUpdate, ToolCallContent,
            ToolCallStatus, ToolCallUpdate,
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
                                    SubagentUpdate::new("s-sub-1a")
                                        .title("Deep Leaf")
                                        .state(StateUpdate::Idle(
                                            IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
                                        )),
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
                                            IdleStateUpdate::new()
                                                .stop_reason(StopReason::Cancelled),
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
                    &ev,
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
                    &ev,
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
}
