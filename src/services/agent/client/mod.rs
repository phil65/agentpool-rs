//! ACP v2 client worker backed by `agent-client-protocol` (`unstable_protocol_v2`).

mod convert;
mod terminal_auth;
#[cfg(test)]
mod tests;

pub use terminal_auth::spawn_terminal_auth;
use convert::{
    build_fork_session_request, build_new_session_request, build_resume_session_request,
    convert_auth_methods, convert_available_commands, convert_config_options,
    convert_elicitation_request, convert_session_info, elicitation_decision_to_response,
    emit_tool_call_update, handle_session_update, register_announced_subagents,
};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v2::schema::{
    AbsolutePath, ArchiveSessionRequest, CancelSessionNotification, CancelTerminalRequest,
    CancelToolCallRequest, CancelledPermissionOutcome, ClientAuthCapabilities, ClientCapabilities,
    ClientSessionCapabilities, CommandsCapabilities, CommandsSkillCapabilities,
    CompleteElicitationNotification, ContentBlock, CreateElicitationRequest,
    CreateElicitationResponse, DeleteSessionRequest, ElicitationAction, ElicitationCapabilities, ElicitationFormCapabilities, ElicitationUrlCapabilities, ErrorCode,
    Implementation, InitializeRequest, ListSessionsRequest, LoginAuthRequest, LogoutAuthRequest,
    MessageMcpRequest, MessageMcpResponse, PermissionOptionKind, PromptSuggestionsCapabilities,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    RequestPermissionSubject, SelectedPermissionOutcome, SessionArchiveFilter,
    SessionConfigOptionValue, SessionId, SessionListCursor, SessionUpdate, SetSessionTitleRequest,
    SkillReference, TerminalAuthCapabilities, TerminalId, TextContent, UnarchiveSessionRequest,
    UpdateSessionNotification,
};
use agent_client_protocol::v2::{
    ActiveSession, ConnectionTo, InitializeOutcome, Responder, SessionSetup,
};
use agent_client_protocol::{Agent, Client, ConnectTo};
use async_channel::{Receiver, Sender};

use super::config::file_to_content_block;
use super::mcp_bridge::McpAcpBridge;
use super::messages::{
    AgentEvent, AgentRequest, AuthMethodUi, ConfigOptionUi, ConfigOptionValueUi,
    ElicitationDecision, FieldPatch, PendingPermission, PermissionDecision, PermissionOptionUi,
    PromptCapabilitiesInfo, SessionCapabilitiesInfo, SessionSetupOptions, SlashCommandUi,
};
use super::profiles::AgentLaunchTarget;
use super::registry::{
    current_platform_key, default_cache_dir, fetch_registry, resolve_registry_agent,
};

type PendingPermissions = Arc<Mutex<HashMap<u64, Sender<PermissionDecision>>>>;
type PendingElicitations = Arc<Mutex<HashMap<u64, Sender<ElicitationDecision>>>>;

/// An open ACP v2 top-level session handle with its latest cached config & commands.
struct ManagedSession {
    handle: ActiveSession<Agent>,
    config_options: Vec<ConfigOptionUi>,
    available_commands: Vec<SlashCommandUi>,
}

/// Shared session & subagent routing table for a single ACP v2 connection.
#[derive(Default)]
struct SessionRouting {
    open_roots: HashSet<String>,
    subagent_to_root: HashMap<String, String>,
}

impl SessionRouting {
    fn add_root(&mut self, sid: &str) {
        self.open_roots.insert(sid.to_string());
    }

    fn remove_root(&mut self, sid: &str) {
        self.open_roots.remove(sid);
        self.subagent_to_root.retain(|_, root| root != sid);
    }

    fn clear(&mut self) {
        self.open_roots.clear();
        self.subagent_to_root.clear();
    }

    /// Resolve a `session_id` to `(owning_root_session_id, is_subagent)`.
    fn resolve(&self, sid: &str) -> Option<(String, bool)> {
        if self.open_roots.contains(sid) {
            Some((sid.to_string(), false))
        } else {
            self.subagent_to_root
                .get(sid)
                .map(|root| (root.clone(), true))
        }
    }

    fn register_subagents_for_root(&mut self, root_sid: &str, update: &SessionUpdate) {
        let mut announced = HashSet::new();
        register_announced_subagents(update, &mut announced);
        for child_sid in announced {
            if child_sid != root_sid {
                self.subagent_to_root
                    .insert(child_sid, root_sid.to_string());
            }
        }
    }
}

fn emit_for_session(tx: &Sender<AgentEvent>, root_sid: Option<&str>, event: AgentEvent) {
    let wrapped = match root_sid {
        Some(sid) => AgentEvent::SessionEvent {
            session_id: sid.to_string(),
            event: Box::new(event),
        },
        None => event,
    };
    let _ = tx.try_send(wrapped);
}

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
            | AgentRequest::Cancel { .. }
            | AgentRequest::CancelSubagent { .. }
            | AgentRequest::CancelToolCall { .. }
            | AgentRequest::CancelTerminal { .. }
            | AgentRequest::NewSession { .. }
            | AgentRequest::CloseSession { .. }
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
    let routing: Arc<Mutex<SessionRouting>> = Arc::new(Mutex::new(SessionRouting::default()));

    let notif_tx = event_tx.clone();
    let notif_routing = routing.clone();
    let perm_tx = event_tx.clone();
    let perm_routing = routing.clone();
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
    let cmd_routing = routing.clone();

    let result = Client
        .v2()
        .name("chatai")
        .on_receive_notification(
            async move |notification: UpdateSessionNotification, _cx: ConnectionTo<Agent>| {
                let sid = notification.session_id.0.as_ref();
                let is_info_update =
                    matches!(notification.update, SessionUpdate::SessionInfoUpdate(_));

                let target = {
                    let mut route = notif_routing.lock().unwrap_or_else(|e| e.into_inner());
                    let resolved = route.resolve(sid);
                    if let Some((ref root_sid, _)) = resolved {
                        route.register_subagents_for_root(root_sid, &notification.update);
                    }
                    resolved
                };

                match target {
                    Some((root_sid, true)) => {
                        let (sub_tx, sub_rx) = async_channel::unbounded::<AgentEvent>();
                        handle_session_update(sid, notification.update, &sub_tx);
                        while let Ok(ev) = sub_rx.try_recv() {
                            let _ = notif_tx.try_send(AgentEvent::SessionEvent {
                                session_id: root_sid.clone(),
                                event: Box::new(AgentEvent::SubagentEvent {
                                    session_id: sid.to_string(),
                                    event: Box::new(ev),
                                }),
                            });
                        }
                    }
                    Some((root_sid, false)) => {
                        if is_info_update {
                            handle_session_update(sid, notification.update, &notif_tx);
                        } else {
                            let (local_tx, local_rx) = async_channel::unbounded::<AgentEvent>();
                            handle_session_update(sid, notification.update, &local_tx);
                            while let Ok(ev) = local_rx.try_recv() {
                                emit_for_session(&notif_tx, Some(&root_sid), ev);
                            }
                        }
                    }
                    None if is_info_update => {
                        handle_session_update(sid, notification.update, &notif_tx);
                    }
                    None => {}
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

                let perm_root_sid = {
                    let route = perm_routing.lock().unwrap_or_else(|e| e.into_inner());
                    route
                        .resolve(request.session_id.0.as_ref())
                        .map(|(root, _)| root)
                };

                // Per ACP v2 spec, apply ToolCallPermissionSubject updates before showing prompt.
                let mut description = request.description.clone();
                if let Some(subject) = &request.subject {
                    match subject {
                        RequestPermissionSubject::ToolCall(tc_subject) => {
                            let (local_tx, local_rx) = async_channel::unbounded::<AgentEvent>();
                            emit_tool_call_update(tc_subject.tool_call.clone(), &local_tx);
                            while let Ok(ev) = local_rx.try_recv() {
                                emit_for_session(&perm_tx, perm_root_sid.as_deref(), ev);
                            }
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

                emit_for_session(
                    &perm_tx,
                    perm_root_sid.as_deref(),
                    AgentEvent::PermissionRequested(PendingPermission {
                        request_id,
                        title: request.title,
                        description,
                        options,
                    }),
                );

                // Spawn so we don't block the JSON-RPC dispatch loop while awaiting user input,
                // and race against peer `$/cancel_request` via `responder.cancellation()`.
                let perm_map_cleanup = perm_map.clone();
                let perm_cancel_tx = perm_tx.clone();
                let perm_cancel_root = perm_root_sid;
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
                            emit_for_session(
                                &perm_cancel_tx,
                                perm_cancel_root.as_deref(),
                                AgentEvent::PermissionCancelled { request_id },
                            );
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
            let mut sessions: HashMap<String, ManagedSession> = HashMap::new();
            let mut default_session_id: Option<String> = None;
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
                    if let Ok(mut route) = cmd_routing.lock() {
                        route.add_root(&sid);
                    }
                    let config_options = convert_config_options(response.config_options);
                    let available_commands = convert_available_commands(response.available_commands);
                    sessions.insert(
                        sid.clone(),
                        ManagedSession {
                            handle: opened,
                            config_options: config_options.clone(),
                            available_commands: available_commands.clone(),
                        },
                    );
                    default_session_id = Some(sid.clone());
                    let _ = cmd_tx.try_send(AgentEvent::Connected {
                        agent_name: agent_name.clone(),
                        agent_version: agent_version.clone(),
                        session_id: sid,
                        config_options,
                        available_commands,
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
                            for (_, s) in sessions.drain() {
                                let _ = s.handle.close().block_task().await;
                            }
                            if let Ok(mut route) = cmd_routing.lock() {
                                route.clear();
                            }
                            break ConnectionExit::Reconnect { target, cwd, setup };
                        }
                        AgentRequest::Disconnect => {
                            for (_, s) in sessions.drain() {
                                let _ = s.handle.close().block_task().await;
                            }
                            if let Ok(mut route) = cmd_routing.lock() {
                                route.clear();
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
                                        &mut sessions,
                                        &mut default_session_id,
                                        &cmd_routing,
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
                                &mut sessions,
                                &mut default_session_id,
                                &cmd_routing,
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
                            for (_, s) in sessions.drain() {
                                let _ = s.handle.close().block_task().await;
                            }
                            default_session_id = None;
                            if let Ok(mut route) = cmd_routing.lock() {
                                route.clear();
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
                            session_id,
                            content,
                            files,
                            skills,
                        } => {
                            let target_sid = session_id.or_else(|| default_session_id.clone());
                            let Some((sid, active)) = target_sid
                                .as_deref()
                                .and_then(|id| sessions.get(id).map(|m| (id.to_string(), &m.handle)))
                            else {
                                let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                    agent_name: agent_name.clone(),
                                    agent_version: agent_version.clone(),
                                    methods: auth_methods.clone(),
                                    message: Some("Authentication is required before sending prompts.".to_string()),
                                });
                                continue;
                            };
                            default_session_id = Some(sid.clone());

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
                                    emit_for_session(
                                        &cmd_tx,
                                        Some(&sid),
                                        AgentEvent::PromptAccepted {
                                            message_id: resp.message_id.to_string(),
                                        },
                                    );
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
                                    emit_for_session(
                                        &cmd_tx,
                                        Some(&sid),
                                        AgentEvent::Error(format!("Prompt rejected: {err}")),
                                    );
                                }
                            }
                        }
                        AgentRequest::Cancel { session_id } => {
                            let target_sid = session_id.or_else(|| default_session_id.clone());
                            if let Some(sid) = target_sid.as_deref()
                                && let Some(managed) = sessions.get(sid)
                                && let Err(err) = managed.handle.cancel_active_work()
                            {
                                emit_for_session(
                                    &cmd_tx,
                                    Some(sid),
                                    AgentEvent::Error(format!("Failed to cancel work: {err}")),
                                );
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
                        AgentRequest::CancelToolCall {
                            session_id,
                            tool_call_id,
                        } => {
                            let target_sid = session_id.or_else(|| default_session_id.clone());
                            if let Some(sid) = target_sid.as_deref()
                                && let Some(managed) = sessions.get(sid)
                            {
                                let req = CancelToolCallRequest::new(
                                    managed.handle.session_id().clone(),
                                    tool_call_id.clone(),
                                );
                                if let Err(err) = connection.send_request(req).block_task().await {
                                    emit_for_session(
                                        &cmd_tx,
                                        Some(sid),
                                        AgentEvent::Error(format!(
                                            "Failed to cancel tool call `{tool_call_id}`: {err}"
                                        )),
                                    );
                                }
                            }
                        }
                        AgentRequest::CancelTerminal {
                            session_id,
                            terminal_id,
                        } => {
                            let target_sid = session_id.or_else(|| default_session_id.clone());
                            if let Some(sid) = target_sid.as_deref()
                                && let Some(managed) = sessions.get(sid)
                            {
                                let req = CancelTerminalRequest::new(
                                    managed.handle.session_id().clone(),
                                    TerminalId::new(terminal_id.clone()),
                                );
                                if let Err(err) = connection.send_request(req).block_task().await {
                                    emit_for_session(
                                        &cmd_tx,
                                        Some(sid),
                                        AgentEvent::Error(format!(
                                            "Failed to cancel terminal `{terminal_id}`: {err}"
                                        )),
                                    );
                                }
                            }
                        }
                        AgentRequest::NewSession { setup } => {
                            last_setup = setup;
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
                                    if let Ok(mut route) = cmd_routing.lock() {
                                        route.add_root(&sid);
                                    }
                                    let config_options =
                                        convert_config_options(response.config_options);
                                    let available_commands =
                                        convert_available_commands(response.available_commands);
                                    sessions.insert(
                                        sid.clone(),
                                        ManagedSession {
                                            handle: new_session,
                                            config_options: config_options.clone(),
                                            available_commands: available_commands.clone(),
                                        },
                                    );
                                    default_session_id = Some(sid.clone());
                                    let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                        session_id: sid,
                                        config_options,
                                        available_commands,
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
                        AgentRequest::CloseSession { session_id } => {
                            if let Some(closed) = sessions.remove(&session_id) {
                                if let Ok(mut route) = cmd_routing.lock() {
                                    route.remove_root(&session_id);
                                }
                                let _ = closed.handle.close().block_task().await;
                                if default_session_id.as_deref() == Some(session_id.as_str()) {
                                    default_session_id = sessions.keys().next().cloned();
                                }
                                let _ = cmd_tx.try_send(AgentEvent::SessionClosed { session_id });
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
                            // If this session is already open in memory, reuse its handle immediately
                            // without closing other open sessions or re-replaying history.
                            if let Some(existing) = sessions.get(&session_id) {
                                default_session_id = Some(session_id.clone());
                                let _ = cmd_tx.try_send(AgentEvent::SessionResumed {
                                    session_id,
                                    title,
                                    config_options: existing.config_options.clone(),
                                    available_commands: existing.available_commands.clone(),
                                });
                                continue;
                            }

                            // Register root routing *before* sending `session/resume` so replayed
                            // `session/update` notifications arriving before `ResumeSessionResponse`
                            // route deterministically into this session's thread.
                            if let Ok(mut route) = cmd_routing.lock() {
                                route.add_root(&session_id);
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
                                    if let Ok(mut route) = cmd_routing.lock() {
                                        route.add_root(&sid);
                                    }
                                    let config_options =
                                        convert_config_options(response.config_options);
                                    let available_commands =
                                        convert_available_commands(response.available_commands);
                                    sessions.insert(
                                        sid.clone(),
                                        ManagedSession {
                                            handle: resumed,
                                            config_options: config_options.clone(),
                                            available_commands: available_commands.clone(),
                                        },
                                    );
                                    default_session_id = Some(sid.clone());
                                    let _ = cmd_tx.try_send(AgentEvent::SessionResumed {
                                        session_id: sid,
                                        title,
                                        config_options,
                                        available_commands,
                                    });
                                }
                                Err(err) if err.code == ErrorCode::AuthRequired => {
                                    if let Ok(mut route) = cmd_routing.lock() {
                                        route.remove_root(&session_id);
                                    }
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some(err.message),
                                    });
                                }
                                Err(err) => {
                                    if let Ok(mut route) = cmd_routing.lock() {
                                        route.remove_root(&session_id);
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
                                    let sid = forked.session_id().to_string();
                                    if let Ok(mut route) = cmd_routing.lock() {
                                        route.add_root(&sid);
                                    }
                                    let config_options =
                                        convert_config_options(response.config_options);
                                    let available_commands =
                                        convert_available_commands(response.available_commands);
                                    sessions.insert(
                                        sid.clone(),
                                        ManagedSession {
                                            handle: forked,
                                            config_options: config_options.clone(),
                                            available_commands: available_commands.clone(),
                                        },
                                    );
                                    default_session_id = Some(sid.clone());
                                    let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                        session_id: sid,
                                        config_options,
                                        available_commands,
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
                            match connection
                                .send_request(ArchiveSessionRequest::new(session_id.clone()))
                                .block_task()
                                .await
                            {
                                Ok(_) => {
                                    sessions.remove(&session_id);
                                    if let Ok(mut route) = cmd_routing.lock() {
                                        route.remove_root(&session_id);
                                    }
                                    if default_session_id.as_deref() == Some(session_id.as_str()) {
                                        default_session_id = sessions.keys().next().cloned();
                                    }
                                    let _ = cmd_tx.try_send(AgentEvent::SessionArchived {
                                        session_id: session_id.clone(),
                                        archived: true,
                                    });
                                    if sessions.is_empty()
                                        && let Ok(SessionSetup {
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
                                        if let Ok(mut route) = cmd_routing.lock() {
                                            route.add_root(&sid);
                                        }
                                        let config_options =
                                            convert_config_options(response.config_options);
                                        let available_commands = convert_available_commands(
                                            response.available_commands,
                                        );
                                        sessions.insert(
                                            sid.clone(),
                                            ManagedSession {
                                                handle: new_session,
                                                config_options: config_options.clone(),
                                                available_commands: available_commands.clone(),
                                            },
                                        );
                                        default_session_id = Some(sid.clone());
                                        let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                            session_id: sid,
                                            config_options,
                                            available_commands,
                                        });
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
                            if let Some(removed) = sessions.remove(&session_id) {
                                if let Ok(mut route) = cmd_routing.lock() {
                                    route.remove_root(&session_id);
                                }
                                let _ = removed.handle.close().block_task().await;
                                if default_session_id.as_deref() == Some(session_id.as_str()) {
                                    default_session_id = sessions.keys().next().cloned();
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
                                    // If no open sessions remain, open a fresh one so the user
                                    // stays ready to chat without manual reconnection.
                                    if sessions.is_empty()
                                        && let Ok(SessionSetup {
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
                                        if let Ok(mut route) = cmd_routing.lock() {
                                            route.add_root(&sid);
                                        }
                                        let config_options =
                                            convert_config_options(response.config_options);
                                        let available_commands = convert_available_commands(
                                            response.available_commands,
                                        );
                                        sessions.insert(
                                            sid.clone(),
                                            ManagedSession {
                                                handle: new_session,
                                                config_options: config_options.clone(),
                                                available_commands: available_commands.clone(),
                                            },
                                        );
                                        default_session_id = Some(sid.clone());
                                        let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                            session_id: sid,
                                            config_options,
                                            available_commands,
                                        });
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
                        AgentRequest::SetConfigOption {
                            session_id,
                            config_id,
                            value,
                        } => {
                            let target_sid = session_id.or_else(|| default_session_id.clone());
                            if let Some(sid) = target_sid
                                && let Some(managed) = sessions.get_mut(&sid)
                            {
                                let wire_val = match value {
                                    ConfigOptionValueUi::Id(id) => SessionConfigOptionValue::id(id),
                                    ConfigOptionValueUi::Boolean(b) => {
                                        SessionConfigOptionValue::Boolean { value: b }
                                    }
                                };
                                match managed
                                    .handle
                                    .set_config_option(config_id, wire_val)
                                    .block_task()
                                    .await
                                {
                                    Ok(resp) => {
                                        let updated =
                                            convert_config_options(resp.config_options);
                                        managed.config_options = updated.clone();
                                        emit_for_session(
                                            &cmd_tx,
                                            Some(&sid),
                                            AgentEvent::ConfigOptionsUpdated(updated),
                                        );
                                    }
                                    Err(err) => {
                                        emit_for_session(
                                            &cmd_tx,
                                            Some(&sid),
                                            AgentEvent::Error(format!(
                                                "Failed to update session option: {err}"
                                            )),
                                        );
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


#[allow(clippy::too_many_arguments)]
async fn ensure_session_connected(
    connection: &ConnectionTo<Agent>,
    abs_cwd: &Path,
    setup: &SessionSetupOptions,
    sessions: &mut HashMap<String, ManagedSession>,
    default_session_id: &mut Option<String>,
    cmd_routing: &Arc<Mutex<SessionRouting>>,
    cmd_tx: &Sender<AgentEvent>,
    agent_name: &str,
    agent_version: &Option<String>,
    auth_methods: &[AuthMethodUi],
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
    list_filter_cwd: bool,
    list_show_archived: bool,
) {
    if let Some((sid, existing)) = default_session_id
        .as_deref()
        .and_then(|id| sessions.get(id).map(|m| (id.to_string(), m)))
        .or_else(|| sessions.iter().next().map(|(id, m)| (id.clone(), m)))
    {
        let _ = cmd_tx.try_send(AgentEvent::Connected {
            agent_name: agent_name.to_string(),
            agent_version: agent_version.clone(),
            session_id: sid,
            config_options: existing.config_options.clone(),
            available_commands: existing.available_commands.clone(),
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
            if let Ok(mut route) = cmd_routing.lock() {
                route.add_root(&sid);
            }
            let config_options = convert_config_options(response.config_options);
            let available_commands = convert_available_commands(response.available_commands);
            sessions.insert(
                sid.clone(),
                ManagedSession {
                    handle: opened,
                    config_options: config_options.clone(),
                    available_commands: available_commands.clone(),
                },
            );
            *default_session_id = Some(sid.clone());
            let _ = cmd_tx.try_send(AgentEvent::Connected {
                agent_name: agent_name.to_string(),
                agent_version: agent_version.clone(),
                session_id: sid,
                config_options,
                available_commands,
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

