//! ACP v2 client worker backed by `agent-client-protocol` (`unstable_protocol_v2`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::schema::{MaybeUndefined, ProtocolVersion};
use agent_client_protocol::v2::schema::{
    AuthMethod, CancelledPermissionOutcome, ClientAuthCapabilities, ClientCapabilities,
    ContentBlock, EmbeddedResourceResource, ErrorCode, Implementation, InitializeRequest,
    LoginAuthRequest, LogoutAuthRequest, PermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, RequestPermissionSubject,
    SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOptions,
    SessionUpdate, StateUpdate, TerminalAuthCapabilities, TextContent, ToolCallContent,
    ToolCallStatus, ToolCallUpdate, UpdateSessionNotification,
};
use agent_client_protocol::v2::{
    ActiveSession, ConnectionTo, InitializeOutcome, Responder, SessionSetup,
};
use agent_client_protocol::{AcpAgent, Agent, Client};
use async_channel::{Receiver, Sender};

use super::config::file_to_content_block;
use super::messages::{
    AgentEvent, AgentRequest, AuthMethodKindUi, AuthMethodUi, ConfigSelectOption, ConfigSelector,
    FieldPatch, PendingPermission, PermissionDecision, PermissionOptionUi,
};

type PendingPermissions = Arc<Mutex<HashMap<u64, Sender<PermissionDecision>>>>;

enum ConnectionExit {
    Disconnected,
    Reconnect { command: String, cwd: PathBuf },
    Shutdown,
}

/// Long-running background task that owns the ACP v2 agent connection lifecycle.
pub async fn run_acp_worker(request_rx: Receiver<AgentRequest>, event_tx: Sender<AgentEvent>) {
    let mut pending_connect: Option<(String, PathBuf)> = None;

    loop {
        let (command, cwd) = match pending_connect.take() {
            Some(target) => target,
            None => match wait_for_connect(&request_rx, &event_tx).await {
                Some(target) => target,
                None => break,
            },
        };

        let _ = event_tx.try_send(AgentEvent::Connecting {
            command: command.clone(),
        });

        match run_single_connection(&command, cwd, &request_rx, &event_tx).await {
            Ok(ConnectionExit::Reconnect { command, cwd }) => {
                pending_connect = Some((command, cwd));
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
) -> Option<(String, PathBuf)> {
    while let Ok(req) = request_rx.recv().await {
        match req {
            AgentRequest::Connect { command, cwd } => return Some((command, cwd)),
            AgentRequest::Prompt { .. } => {
                let _ = event_tx.try_send(AgentEvent::Error(
                    "Not connected to an ACP v2 agent. Enter an agent command and click Connect."
                        .to_string(),
                ));
            }
            AgentRequest::Disconnect
            | AgentRequest::Authenticate { .. }
            | AgentRequest::RetrySession
            | AgentRequest::Logout
            | AgentRequest::Cancel
            | AgentRequest::NewSession
            | AgentRequest::SetConfigOption { .. }
            | AgentRequest::RespondPermission { .. } => {}
        }
    }
    None
}

async fn run_single_connection(
    command: &str,
    cwd: PathBuf,
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
) -> anyhow::Result<ConnectionExit> {
    let agent = AcpAgent::from_str(command)
        .map_err(|e| anyhow::anyhow!("Invalid agent command `{command}`: {e}"))?;

    let base_command = command.to_string();
    let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

    let pending_permissions: PendingPermissions = Arc::new(Mutex::new(HashMap::new()));
    let next_permission_id = Arc::new(AtomicU64::new(1));
    let active_session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let notif_tx = event_tx.clone();
    let notif_sid = active_session_id.clone();
    let perm_tx = event_tx.clone();
    let perm_map = pending_permissions.clone();
    let perm_counter = next_permission_id.clone();

    let exit_slot: Arc<Mutex<Option<ConnectionExit>>> = Arc::new(Mutex::new(None));
    let exit_slot_inner = exit_slot.clone();
    let cmd_rx = request_rx.clone();
    let cmd_tx = event_tx.clone();
    let cmd_perm_map = pending_permissions.clone();
    let cmd_sid = active_session_id.clone();

    let result = Client
        .v2()
        .name("chatai")
        .on_receive_notification(
            async move |notification: UpdateSessionNotification, _cx: ConnectionTo<Agent>| {
                let matches_active = notif_sid
                    .lock()
                    .ok()
                    .and_then(|g| {
                        g.as_ref()
                            .map(|id| id == notification.session_id.0.as_ref())
                    })
                    .unwrap_or(true);
                if matches_active {
                    handle_session_update(notification.update, &notif_tx);
                }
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

                // Spawn so we don't block the JSON-RPC dispatch loop while awaiting user input.
                let perm_map_cleanup = perm_map.clone();
                connection.spawn(async move {
                    let outcome = match decision_rx.recv().await {
                        Ok(PermissionDecision::Selected(option_id)) => {
                            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                option_id,
                            ))
                        }
                        Ok(PermissionDecision::Cancelled) | Err(_) => {
                            RequestPermissionOutcome::Cancelled(CancelledPermissionOutcome::new())
                        }
                    };

                    if let Ok(mut guard) = perm_map_cleanup.lock() {
                        guard.remove(&request_id);
                    }

                    responder.respond(RequestPermissionResponse::new(outcome))
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, move |connection: ConnectionTo<Agent>| async move {
            // 1. ACP v2 Handshake (advertising terminal auth support)
            let init_req = InitializeRequest::new(
                ProtocolVersion::V2,
                Implementation::new("chatai", env!("CARGO_PKG_VERSION")),
            )
            .capabilities(
                ClientCapabilities::new().auth(
                    ClientAuthCapabilities::new().terminal(TerminalAuthCapabilities::new()),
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

            let embedded_context = session_caps
                .prompt
                .as_ref()
                .and_then(|p| p.embedded_context.as_ref())
                .is_some();

            let agent_name = init_resp
                .info
                .title
                .clone()
                .unwrap_or_else(|| init_resp.info.name.clone());
            let agent_version =
                (!init_resp.info.version.is_empty()).then(|| init_resp.info.version.clone());
            let auth_methods = convert_auth_methods(&base_command, init_resp.auth_methods);

            // 2. Attempt to create initial v2 session (may return AuthRequired -32000)
            let mut session: Option<ActiveSession<Agent>> = None;
            let mut last_config_options: Vec<ConfigSelector> = Vec::new();

            match connection
                .build_session(&abs_cwd)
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
                    session = Some(opened);
                    let _ = cmd_tx.try_send(AgentEvent::Connected {
                        agent_name: agent_name.clone(),
                        agent_version: agent_version.clone(),
                        session_id: sid,
                        config_options: last_config_options.clone(),
                        auth_methods: auth_methods.clone(),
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
                        AgentRequest::Connect { command, cwd } => {
                            if let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                            }
                            break ConnectionExit::Reconnect { command, cwd };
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
                                        &mut session,
                                        &mut last_config_options,
                                        &cmd_sid,
                                        &cmd_tx,
                                        &agent_name,
                                        &agent_version,
                                        &auth_methods,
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
                                &mut session,
                                &mut last_config_options,
                                &cmd_sid,
                                &cmd_tx,
                                &agent_name,
                                &agent_version,
                                &auth_methods,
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
                        AgentRequest::Prompt { content, files } => {
                            let Some(active) = &session else {
                                let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                    agent_name: agent_name.clone(),
                                    agent_version: agent_version.clone(),
                                    methods: auth_methods.clone(),
                                    message: Some("Authentication is required before sending prompts.".to_string()),
                                });
                                continue;
                            };

                            let mut blocks = vec![ContentBlock::Text(TextContent::new(content))];
                            for path in files {
                                blocks.push(file_to_content_block(&path, embedded_context));
                            }

                            // In ACP v2, `session/prompt` returns once accepted;
                            // output and idle completion arrive asynchronously via `session/update`.
                            if let Err(err) = active.send_prompt_blocks(blocks).block_task().await {
                                if err.code == ErrorCode::AuthRequired {
                                    let _ = cmd_tx.try_send(AgentEvent::AuthRequired {
                                        agent_name: agent_name.clone(),
                                        agent_version: agent_version.clone(),
                                        methods: auth_methods.clone(),
                                        message: Some(err.message),
                                    });
                                } else {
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
                        AgentRequest::NewSession => {
                            if let Some(active) = session.take() {
                                let _ = active.close().block_task().await;
                            }
                            match connection
                                .build_session(&abs_cwd)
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
                                    session = Some(new_session);
                                    let _ = cmd_tx.try_send(AgentEvent::SessionCreated {
                                        session_id: sid,
                                        config_options: last_config_options.clone(),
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
                                        "Failed to create new session: {err}"
                                    )));
                                }
                            }
                        }
                        AgentRequest::SetConfigOption {
                            config_id,
                            value_id,
                        } => {
                            if let Some(active) = &session {
                                match active
                                    .set_config_option(
                                        config_id,
                                        SessionConfigOptionValue::id(value_id),
                                    )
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
                    },
                }
            };

            if let Ok(mut guard) = cmd_perm_map.lock() {
                for (_, tx) in guard.drain() {
                    let _ = tx.try_send(PermissionDecision::Cancelled);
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
    session: &mut Option<ActiveSession<Agent>>,
    last_config_options: &mut Vec<ConfigSelector>,
    cmd_sid: &Arc<Mutex<Option<String>>>,
    cmd_tx: &Sender<AgentEvent>,
    agent_name: &str,
    agent_version: &Option<String>,
    auth_methods: &[AuthMethodUi],
) {
    if let Some(existing) = session.as_ref() {
        let _ = cmd_tx.try_send(AgentEvent::Connected {
            agent_name: agent_name.to_string(),
            agent_version: agent_version.clone(),
            session_id: existing.session_id().to_string(),
            config_options: last_config_options.clone(),
            auth_methods: auth_methods.to_vec(),
        });
        return;
    }

    match connection
        .build_session(abs_cwd)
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
            *session = Some(opened);
            let _ = cmd_tx.try_send(AgentEvent::Connected {
                agent_name: agent_name.to_string(),
                agent_version: agent_version.clone(),
                session_id: sid,
                config_options: last_config_options.clone(),
                auth_methods: auth_methods.to_vec(),
            });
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

fn convert_auth_methods(base_command: &str, methods: Vec<AuthMethod>) -> Vec<AuthMethodUi> {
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
                let env = term_method
                    .env
                    .into_iter()
                    .map(|e| (e.name, e.value))
                    .collect();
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

fn handle_session_update(update: SessionUpdate, event_tx: &Sender<AgentEvent>) {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                let _ = event_tx.try_send(AgentEvent::AgentMessageChunk {
                    message_id: chunk.message_id.to_string(),
                    text,
                });
            }
        }
        SessionUpdate::AgentMessage(msg) => {
            let content = match msg.content {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(blocks) => FieldPatch::Set(content_blocks_to_markdown(&blocks)),
            };
            let _ = event_tx.try_send(AgentEvent::AgentMessagePatch {
                message_id: msg.message_id.to_string(),
                content,
            });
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
                MaybeUndefined::Value(blocks) => FieldPatch::Set(content_blocks_to_markdown(&blocks)),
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
            if let Some(content) = format_tool_call_item(&chunk.content) {
                let _ = event_tx.try_send(AgentEvent::ToolCallContentChunk {
                    id: chunk.tool_call_id.to_string(),
                    content,
                });
            }
        }
        SessionUpdate::StateUpdate(state) => match state {
            StateUpdate::Idle(idle) => {
                let _ = event_tx.try_send(AgentEvent::SessionState {
                    is_busy: false,
                    stop_reason: idle.stop_reason.map(|r| format!("{r:?}")),
                });
            }
            StateUpdate::Running(_) | StateUpdate::RequiresAction(_) | StateUpdate::Unknown(_) => {
                let _ = event_tx.try_send(AgentEvent::SessionState {
                    is_busy: true,
                    stop_reason: None,
                });
            }
            _ => {
                let _ = event_tx.try_send(AgentEvent::SessionState {
                    is_busy: true,
                    stop_reason: None,
                });
            }
        },
        SessionUpdate::ConfigOptionUpdate(cfg_update) => {
            let _ = event_tx.try_send(AgentEvent::ConfigOptionsUpdated(convert_config_options(
                cfg_update.config_options,
            )));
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
    let status = match tc.status {
        MaybeUndefined::Value(s) => FieldPatch::Set(format_tool_status(s)),
        MaybeUndefined::Null => FieldPatch::Set("pending".to_string()),
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let content = match tc.content {
        MaybeUndefined::Value(items) => match format_tool_call_content(&items) {
            Some(text) => FieldPatch::Set(text),
            None => FieldPatch::Clear,
        },
        MaybeUndefined::Null => FieldPatch::Clear,
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };

    let _ = event_tx.try_send(AgentEvent::ToolCallUpdate {
        id: tc.tool_call_id.to_string(),
        title,
        status,
        content,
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
        _ => None,
    }
}

fn format_tool_call_item(item: &ToolCallContent) -> Option<String> {
    match item {
        ToolCallContent::Content(content) => content_block_to_markdown(&content.content)
            .filter(|t| !t.trim().is_empty()),
        ToolCallContent::Diff(diff) => {
            if let Some(patch) = &diff.patch {
                Some(format!("```diff\n{}\n```", patch.text))
            } else {
                Some(format!("Updated {} file(s)", diff.changes.len()))
            }
        }
        ToolCallContent::Terminal(term) => Some(format!("Terminal `{}`", term.terminal_id)),
        ToolCallContent::Session(session_ref) => {
            Some(format!("Subagent session `{}`", session_ref.session_id))
        }
        _ => None,
    }
}

fn format_tool_call_content(items: &[ToolCallContent]) -> Option<String> {
    let parts: Vec<String> = items.iter().filter_map(format_tool_call_item).collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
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

fn convert_config_options(options: Vec<SessionConfigOption>) -> Vec<ConfigSelector> {
    options
        .into_iter()
        .filter_map(|opt| {
            let is_model = matches!(opt.category, Some(SessionConfigOptionCategory::Model));
            match opt.kind {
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
                    Some(ConfigSelector {
                        id: opt.config_id.to_string(),
                        name: opt.name,
                        is_model,
                        current_value: select.current_value.to_string(),
                        options: flat_options,
                    })
                }
                _ => None,
            }
        })
        .collect()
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
            SessionUpdate::StateUpdate(StateUpdate::Running(RunningStateUpdate::new())),
            &tx,
        );
        handle_session_update(
            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text(TextContent::new("Hello ")),
                MessageId::new("m1"),
            )),
            &tx,
        );
        handle_session_update(
            SessionUpdate::AgentMessage(
                AgentMessage::new(MessageId::new("m1"))
                    .content(vec![ContentBlock::Text(TextContent::new("Hello world"))]),
            ),
            &tx,
        );
        handle_session_update(
            SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new(ToolCallId::new("tc1"))
                    .title("Read file")
                    .status(ToolCallStatus::InProgress),
            ),
            &tx,
        );
        handle_session_update(
            SessionUpdate::StateUpdate(StateUpdate::Idle(
                IdleStateUpdate::new().stop_reason(StopReason::EndTurn),
            )),
            &tx,
        );

        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentEvent::SessionState { is_busy: true, .. }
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
            AgentEvent::SessionState {
                is_busy: false,
                stop_reason: Some(_)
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

        let ui = convert_auth_methods("claude-agent-acp", methods);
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
}
