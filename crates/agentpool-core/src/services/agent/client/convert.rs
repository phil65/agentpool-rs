//! Pure GPUI-free converters between ACP v2 schema types and `chatai` UI/domain types.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v2::schema::{
    AbsolutePath, AuthAccount, AuthMethod, AuthState, AvailableCommand, AvailableCommandInput,
    BackgroundWork, CompactionStatus, ContentBlock, CreateElicitationRequest,
    CreateElicitationResponse, CursorAnchor, CursorAnchorPosition, CursorId,
    ElicitationAcceptAction, ElicitationAction, ElicitationContentValue, ElicitationMode,
    ElicitationPropertySchema, EmbeddedResourceResource, EnvVariable, ForkSessionRequest,
    HttpHeader, InitialSessionConfigOption, LlmProtocol, McpServer, McpServerHttp, McpServerStdio,
    MultiSelectItems, NewSessionRequest, PlanEntryPriority, PlanEntryStatus, PlanUpdateContent,
    PromptSuggestion, ProviderInfo, QuotaMeterStatus, QuotaPool, QuotaPoolState, ReplayFrom,
    ReplayFromStart, RequestPermissionSubject, ResumeSessionRequest, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectOptions, SessionInfo, SessionStatus, SessionUpdate, StateUpdate,
    StringFormat, SystemPrompt, SystemPromptMode, TextContent, ToolCallContent, ToolCallStatus,
    ToolCallUpdate, ToolKind, Usage,
};
use base64::Engine as _;

use super::terminal_auth::format_terminal_command;
use crate::services::agent::mcp_bridge::{AcpMcpServerSpec, McpAcpBridge};
use crate::services::agent::messages::{
    AgentEvent, AuthAccountUi, AuthMethodKindUi, AuthMethodUi, AuthStateUi, AuthStatusInfo,
    BackgroundWorkUi, ConfigCategoryUi, ConfigOptionKindUi, ConfigOptionUi, ConfigSelectOption,
    CostInfo, CursorAnchorUi, CursorCapabilitiesUi, CursorPositionUi, ElicitationChoice,
    ElicitationDecision, ElicitationField, ElicitationFieldKind, ElicitationModeUi,
    ElicitationValue, FieldPatch, LlmProtocolUi, McpServerConfig, PendingElicitation,
    PermissionCommand, PlanContentUi, PlanItemStatus, PlanItemUi, PlanSnapshot, PromptSuggestionUi,
    ProviderCurrentConfigUi, ProviderInfoUi, QuotaMeterStatusUi, QuotaMeterUi, QuotaPoolStateUi,
    QuotaPoolUi, SessionActivity, SessionCapabilitiesInfo, SessionSetupOptions, SessionStatusUi,
    SessionSummary, SlashCommandUi, SystemPromptModeUi, TerminalExitInfo, TextFormat,
    TokenUsageBreakdown, ToolCallBlock, ToolCallLocationUi, WorkspaceMcpTarget,
};
use crate::services::agent::profiles::find_in_path;
use crate::services::workspace_mcp::WORKSPACE_MCP_SERVER_NAME;

pub(super) fn convert_quota_pools(pools: Vec<QuotaPool>) -> Vec<QuotaPoolUi> {
    pools
        .into_iter()
        .map(|pool| QuotaPoolUi {
            id: pool.pool_id.0.to_string(),
            label: pool.label,
            description: pool.description,
            state: pool.state.map(|state| match state {
                QuotaPoolState::Available => QuotaPoolStateUi::Available,
                QuotaPoolState::Exhausted => QuotaPoolStateUi::Exhausted,
                _ => QuotaPoolStateUi::Unavailable,
            }),
            meters: pool
                .meters
                .into_iter()
                .map(|meter| QuotaMeterUi {
                    id: meter.meter_id.0.to_string(),
                    label: meter.label,
                    used_percent: meter.used_percent,
                    used: meter.used,
                    limit: meter.limit,
                    remaining: meter.remaining,
                    unit: meter.unit,
                    window: meter.window,
                    resets_at: meter.resets_at,
                    status: meter.status.and_then(|status| match status {
                        QuotaMeterStatus::Ok => Some(QuotaMeterStatusUi::Ok),
                        QuotaMeterStatus::Warning => Some(QuotaMeterStatusUi::Warning),
                        QuotaMeterStatus::Exceeded => Some(QuotaMeterStatusUi::Exceeded),
                        _ => None,
                    }),
                })
                .collect(),
        })
        .collect()
}

/// The absolute path of an MCP server's `command`, which the agent runs. A plain name is looked
/// up in `PATH`, never in the current directory; it stays as it is if it is not found. Symlinks
/// are kept: the `bin/python` of a virtualenv only works under that path.
fn absolute_command(command: &Path) -> PathBuf {
    let absolute = if command.components().count() > 1 {
        std::path::absolute(command).ok()
    } else {
        find_in_path(command, std::env::var_os("PATH").as_deref())
    };
    absolute.unwrap_or_else(|| command.to_path_buf())
}

pub(super) fn convert_mcp_servers(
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
                let abs_cmd = AbsolutePath::new(absolute_command(command));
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

pub(super) fn convert_mcp_servers_with_workspace(
    servers: &[McpServerConfig],
    workspace_mcp: Option<&WorkspaceMcpTarget>,
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
) -> Vec<McpServer> {
    let mut out = convert_mcp_servers(servers, capabilities, bridge);
    let Some(target) = workspace_mcp else {
        return out;
    };
    let already_present = servers
        .iter()
        .any(|s| s.name().trim() == WORKSPACE_MCP_SERVER_NAME);
    if already_present {
        return out;
    }

    // Prefer zero-socket in-process MCP-over-ACP when the agent supports it.
    if capabilities.can_mcp_acp
        && let Some(acp_server) = bridge.register_workspace_mcp()
    {
        out.push(McpServer::Acp(acp_server));
        return out;
    }

    // Fallback to ephemeral loopback Streamable HTTP with Bearer auth.
    if capabilities.can_mcp_http
        && let Some(url) = target
            .http_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    {
        let mut headers = Vec::new();
        if let Some(tok) = target
            .http_bearer_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            headers.push(HttpHeader::new(
                "Authorization".to_string(),
                format!("Bearer {tok}"),
            ));
        }
        out.push(McpServer::Http(
            McpServerHttp::new(WORKSPACE_MCP_SERVER_NAME.to_string(), url.to_string())
                .headers(headers),
        ));
    }

    out
}

/// Add the built-in `agentpool-local` server when the connection has one (its profile
/// enabled it, see `run_connection_with_transport_and_bridge`) and the agent can reach it
/// over MCP-over-ACP. It is never offered over loopback HTTP: a remote agent could not reach
/// that, and a local one has its own tools.
///
/// The additional directories become accessible. The session's own directory does not, as the
/// agent may have chosen it (its session list); the worker opens those chosen on this machine.
fn append_local_tools(
    out: &mut Vec<McpServer>,
    setup: &SessionSetupOptions,
    capabilities: &SessionCapabilitiesInfo,
    bridge: &McpAcpBridge,
) {
    if !capabilities.can_mcp_acp {
        return;
    }
    let dirs = setup.additional_directories.iter().map(PathBuf::as_path);
    if let Some(server) = bridge.attach_local_tools(dirs) {
        out.push(McpServer::Acp(server));
    }
}

pub(super) fn build_new_session_request(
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
    let mut mcp_servers = convert_mcp_servers_with_workspace(
        &setup.mcp_servers,
        setup.workspace_mcp.as_ref(),
        capabilities,
        bridge,
    );
    append_local_tools(&mut mcp_servers, setup, capabilities, bridge);
    if !mcp_servers.is_empty() {
        req = req.mcp_servers(mcp_servers);
    }
    if let Some(sp) = build_system_prompt(setup, capabilities) {
        req = req.system_prompt(sp);
    }
    if capabilities.can_session_options {
        req = req.config_options(initial_config_options(&setup.initial_config_options));
    }
    req
}

fn build_system_prompt(
    setup: &SessionSetupOptions,
    capabilities: &SessionCapabilitiesInfo,
) -> Option<SystemPrompt> {
    if !capabilities.can_system_prompt {
        return None;
    }
    let prompt = setup.system_prompt.as_deref().map(str::trim)?;
    if prompt.is_empty() {
        return None;
    }
    let mode = match setup.system_prompt_mode {
        SystemPromptModeUi::Override if capabilities.can_system_prompt_override => {
            SystemPromptMode::Override
        }
        SystemPromptModeUi::Append | SystemPromptModeUi::Override => SystemPromptMode::Append,
    };
    Some(
        SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(
            prompt.to_string(),
        ))])
        .mode(mode),
    )
}

fn initial_config_options(
    values: &[(String, serde_json::Value)],
) -> Vec<InitialSessionConfigOption> {
    values
        .iter()
        .filter_map(|(id, value)| {
            let value = match value {
                serde_json::Value::String(value) => SessionConfigOptionValue::id(value.clone()),
                serde_json::Value::Bool(value) => SessionConfigOptionValue::boolean(*value),
                _ => return None,
            };
            Some(InitialSessionConfigOption::new(id.clone(), value))
        })
        .collect()
}

pub(super) fn build_resume_session_request(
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
    let mut mcp_servers = convert_mcp_servers_with_workspace(
        &setup.mcp_servers,
        setup.workspace_mcp.as_ref(),
        capabilities,
        bridge,
    );
    append_local_tools(&mut mcp_servers, setup, capabilities, bridge);
    if !mcp_servers.is_empty() {
        req = req.mcp_servers(mcp_servers);
    }
    if let Some(sp) = build_system_prompt(setup, capabilities) {
        req = req.system_prompt(sp);
    }
    if capabilities.can_session_options {
        req = req.config_options(initial_config_options(&setup.initial_config_options));
    }
    req
}

pub(super) fn build_fork_session_request(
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
    let mut mcp_servers = convert_mcp_servers_with_workspace(
        &setup.mcp_servers,
        setup.workspace_mcp.as_ref(),
        capabilities,
        bridge,
    );
    append_local_tools(&mut mcp_servers, setup, capabilities, bridge);
    if !mcp_servers.is_empty() {
        req = req.mcp_servers(mcp_servers);
    }
    if let Some(sp) = build_system_prompt(setup, capabilities) {
        req = req.system_prompt(sp);
    }
    req
}

pub(super) fn convert_session_info(info: SessionInfo) -> SessionSummary {
    SessionSummary {
        session_id: info.session_id.to_string(),
        cwd: info.cwd.0,
        additional_directories: info
            .additional_directories
            .into_iter()
            .map(|p| p.0)
            .collect(),
        title: info.title,
        updated_at: info.updated_at,
        archived: info.archived.unwrap_or(false),
    }
}

pub(super) fn convert_auth_methods(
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

pub(super) fn handle_session_update(
    session_id: &str,
    update: SessionUpdate,
    emit: &mut impl FnMut(AgentEvent),
) {
    match update {
        SessionUpdate::UserMessageChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                emit(AgentEvent::UserMessageChunk {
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
            emit(AgentEvent::UserMessagePatch {
                message_id: msg.message_id.to_string(),
                content,
            });
        }
        SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
            ContentBlock::Image(image) => {
                emit(AgentEvent::AgentImageChunk {
                    message_id: chunk.message_id.to_string(),
                    mime_type: image.mime_type.to_string(),
                    data_base64: image.data,
                });
            }
            ContentBlock::Audio(audio) => {
                emit(AgentEvent::AgentAudioChunk {
                    message_id: chunk.message_id.to_string(),
                    mime_type: audio.mime_type.to_string(),
                    data_base64: audio.data,
                });
            }
            other => {
                if let Some(text) = content_block_to_markdown(&other) {
                    emit(AgentEvent::AgentMessageChunk {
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
                    emit(AgentEvent::AgentMessagePatch {
                        message_id,
                        content: FieldPatch::Unchanged,
                    });
                }
                MaybeUndefined::Null => {
                    emit(AgentEvent::AgentMessagePatch {
                        message_id,
                        content: FieldPatch::Clear,
                    });
                }
                MaybeUndefined::Value(blocks) => {
                    let mut text_parts = Vec::new();
                    let mut images = Vec::new();
                    let mut audios = Vec::new();
                    for block in blocks {
                        match block {
                            ContentBlock::Image(img) => images.push(img),
                            ContentBlock::Audio(aud) => audios.push(aud),
                            other => {
                                if let Some(t) = content_block_to_markdown(&other) {
                                    text_parts.push(t);
                                }
                            }
                        }
                    }
                    if !text_parts.is_empty() || (images.is_empty() && audios.is_empty()) {
                        emit(AgentEvent::AgentMessagePatch {
                            message_id: message_id.clone(),
                            content: FieldPatch::Set(text_parts.join("")),
                        });
                    }
                    for img in images {
                        emit(AgentEvent::AgentImageChunk {
                            message_id: message_id.clone(),
                            mime_type: img.mime_type.to_string(),
                            data_base64: img.data,
                        });
                    }
                    for aud in audios {
                        emit(AgentEvent::AgentAudioChunk {
                            message_id: message_id.clone(),
                            mime_type: aud.mime_type.to_string(),
                            data_base64: aud.data,
                        });
                    }
                }
            }
        }
        SessionUpdate::AgentThoughtChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                emit(AgentEvent::AgentThoughtChunk {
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
            emit(AgentEvent::AgentThoughtPatch {
                message_id: msg.message_id.to_string(),
                content,
            });
        }
        SessionUpdate::ToolCallUpdate(tc) => {
            emit_tool_call_update(tc, emit);
        }
        SessionUpdate::ToolCallContentChunk(chunk) => {
            if let Some(block) = convert_tool_call_item(&chunk.content) {
                emit(AgentEvent::ToolCallContentChunk {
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
            emit(AgentEvent::TerminalUpdated {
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
                    emit(AgentEvent::TerminalOutputChunk {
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
            let background = extract_state_background(&state);
            emit(AgentEvent::SessionState(convert_state_update(state)));
            if let Some(items) = background {
                emit(AgentEvent::BackgroundWorkUpdated(items));
            }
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
            emit(AgentEvent::SubagentUpdated {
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
            emit(AgentEvent::SessionMessagePatch {
                message_id: msg.message_id.0.to_string(),
                sender_session_id,
                recipient_session_id,
                content,
            });
        }
        SessionUpdate::SessionMessageChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                emit(AgentEvent::SessionMessageChunk {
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
            emit(AgentEvent::CompactionUpdate {
                id: comp.compaction_id.to_string(),
                status,
                summary,
                error,
            });
        }
        SessionUpdate::CompactionSummaryChunk(chunk) => {
            if let Some(text) = content_block_to_markdown(&chunk.content) {
                emit(AgentEvent::CompactionSummaryChunk {
                    id: chunk.compaction_id.to_string(),
                    text,
                });
            }
        }
        SessionUpdate::ConfigOptionUpdate(cfg_update) => {
            emit(AgentEvent::ConfigOptionsUpdated(convert_config_options(
                cfg_update.config_options,
            )));
        }
        SessionUpdate::AvailableCommandsUpdate(cmds_update) => {
            emit(AgentEvent::AvailableCommandsUpdated(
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
            emit(AgentEvent::SessionInfoUpdated {
                session_id: session_id.to_string(),
                title,
                updated_at,
            });
        }
        SessionUpdate::UsageUpdate(usage) => {
            let used = match usage.used {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(v) => FieldPatch::Set(v),
            };
            let size = match usage.size {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(v) => FieldPatch::Set(v),
            };
            let cost = match usage.cost {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(c) => FieldPatch::Set(CostInfo {
                    amount: c.amount,
                    currency: c.currency,
                }),
            };
            let cumulative = match usage.cumulative_usage {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(total) => FieldPatch::Set(convert_token_usage(&total.usage)),
            };
            emit(AgentEvent::UsageUpdated {
                used,
                size,
                cost,
                cumulative,
            });
        }
        SessionUpdate::TokenUsage(update) => {
            emit(AgentEvent::TokenUsage(convert_token_usage(&update.usage)));
        }
        SessionUpdate::PlanUpdate(plan_update) => {
            if let Some(snapshot) = convert_plan_update(plan_update.plan) {
                emit(AgentEvent::PlanUpdated(snapshot));
            }
        }
        SessionUpdate::PlanRemoved(removed) => {
            emit(AgentEvent::PlanRemoved {
                plan_id: removed.plan_id.to_string(),
            });
        }
        SessionUpdate::ReplayComplete(_) => {
            emit(AgentEvent::ReplayComplete);
        }
        SessionUpdate::PromptSuggestionsUpdate(upd) => {
            let suggestions = upd
                .suggestions
                .into_iter()
                .filter_map(convert_prompt_suggestion)
                .collect();
            emit(AgentEvent::PromptSuggestionsUpdated(suggestions));
        }
        SessionUpdate::CursorUpdate(upd) => {
            let anchor = upd.anchor.and_then(convert_cursor_anchor);
            let capabilities = match upd.capabilities {
                MaybeUndefined::Undefined => FieldPatch::Unchanged,
                MaybeUndefined::Null => FieldPatch::Clear,
                MaybeUndefined::Value(caps) => FieldPatch::Set(CursorCapabilitiesUi {
                    can_fork: caps.fork.is_some(),
                    can_rewind: caps.rewind.is_some(),
                }),
            };
            emit(AgentEvent::CursorUpdated {
                session_id: session_id.to_string(),
                cursor: Some(upd.cursor_id.to_string()),
                anchor,
                capabilities,
            });
        }
        SessionUpdate::SessionRewound(upd) => {
            emit(AgentEvent::SessionRewound {
                session_id: session_id.to_string(),
                cursor_id: upd.cursor_id.to_string(),
            });
        }
        SessionUpdate::Notice(notice) => {
            let text = match notice.description {
                Some(desc) if !desc.trim().is_empty() => format!("{}: {desc}", notice.title),
                _ => notice.title,
            };
            emit(AgentEvent::Notice(text));
        }
        other => {
            tracing::debug!("Ignoring unhandled ACP v2 session update: {other:?}");
        }
    }
}

pub(super) fn register_announced_subagents(
    update: &SessionUpdate,
    subagents: &mut HashSet<String>,
) {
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

fn convert_background_work(item: &BackgroundWork) -> BackgroundWorkUi {
    match item {
        BackgroundWork::Terminal(t) => BackgroundWorkUi::Terminal {
            terminal_id: t.terminal_id.to_string(),
        },
        BackgroundWork::ToolCall(tc) => BackgroundWorkUi::ToolCall {
            tool_call_id: tc.tool_call_id.to_string(),
        },
        BackgroundWork::Subagent(sub) => BackgroundWorkUi::Subagent {
            session_id: sub.session_id.to_string(),
        },
        BackgroundWork::Other(other) => BackgroundWorkUi::Other {
            kind: other.kind.clone(),
        },
        _ => BackgroundWorkUi::Other {
            kind: "background".to_string(),
        },
    }
}

fn convert_token_usage(usage: &Usage) -> TokenUsageBreakdown {
    TokenUsageBreakdown {
        total_tokens: usage.total_tokens,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        thought_tokens: usage.thought_tokens,
        cached_read_tokens: usage.cached_read_tokens,
        cached_write_tokens: usage.cached_write_tokens,
    }
}

fn extract_state_background(state: &StateUpdate) -> Option<Vec<BackgroundWorkUi>> {
    let raw = match state {
        StateUpdate::Idle(s) => s.background.as_deref(),
        StateUpdate::Running(s) => s.background.as_deref(),
        StateUpdate::RequiresAction(s) => s.background.as_deref(),
        _ => None,
    }?;
    Some(raw.iter().map(convert_background_work).collect())
}

pub(super) fn convert_state_update(state: StateUpdate) -> SessionActivity {
    match state {
        StateUpdate::Idle(idle) => SessionActivity::Idle {
            stop_reason: idle.stop_reason.map(|r| format!("{r:?}")),
        },
        StateUpdate::RequiresAction(_) => SessionActivity::RequiresAction,
        StateUpdate::Running(_) | StateUpdate::Unknown(_) => SessionActivity::Running,
        _ => SessionActivity::Running,
    }
}

pub(super) fn convert_available_commands(commands: Vec<AvailableCommand>) -> Vec<SlashCommandUi> {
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

pub(super) fn convert_plan_update(plan: PlanUpdateContent) -> Option<PlanSnapshot> {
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

fn convert_text_format(format: &StringFormat) -> TextFormat {
    match format {
        StringFormat::Email => TextFormat::Email,
        StringFormat::Uri => TextFormat::Uri,
        StringFormat::Date => TextFormat::Date,
        StringFormat::DateTime => TextFormat::DateTime,
        StringFormat::Other(other) => TextFormat::Other(other.clone()),
        other => TextFormat::Other(format!("{other:?}")),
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

pub(super) fn emit_tool_call_update(tc: ToolCallUpdate, emit: &mut impl FnMut(AgentEvent)) {
    let title = match tc.title {
        MaybeUndefined::Value(t) => FieldPatch::Set(t),
        MaybeUndefined::Null => FieldPatch::Clear,
        MaybeUndefined::Undefined => FieldPatch::Unchanged,
    };
    let name = match tc.name {
        MaybeUndefined::Value(n) if !n.trim().is_empty() => Some(n),
        _ => None,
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

    emit(AgentEvent::ToolCallUpdate {
        id: tc.tool_call_id.to_string(),
        title,
        name,
        kind,
        status,
        blocks,
        locations,
        raw_input,
        raw_output,
        cancellable,
    });
}

/// What a `session/request_permission` subject contributes to the prompt.
pub(super) struct PermissionSubjectParts {
    /// The subject's tool call, to apply before the prompt shows (ACP v2: its fields update
    /// the tool call it names).
    pub tool_call: Option<ToolCallUpdate>,
    /// The command a command subject asks about.
    pub command: Option<PermissionCommand>,
    /// The request's description, with a "Command: … (in …)" line for a command subject.
    pub description: Option<String>,
}

pub(super) fn permission_subject(
    subject: Option<&RequestPermissionSubject>,
    description: Option<String>,
) -> PermissionSubjectParts {
    let mut parts = PermissionSubjectParts {
        tool_call: None,
        command: None,
        description,
    };
    match subject {
        Some(RequestPermissionSubject::ToolCall(tc_subject)) => {
            parts.tool_call = Some(tc_subject.tool_call.clone());
        }
        Some(RequestPermissionSubject::Command(cmd_subject)) => {
            let cmd_line = format!(
                "Command: `{}` (in `{}`)",
                cmd_subject.command,
                cmd_subject.cwd.0.display()
            );
            parts.description = Some(match parts.description.take() {
                Some(desc) => format!("{desc}\n{cmd_line}"),
                None => cmd_line,
            });
            parts.command = Some(PermissionCommand {
                command: cmd_subject.command.clone(),
                cwd: Some(cmd_subject.cwd.0.clone()),
            });
        }
        _ => {}
    }
    parts
}

fn convert_cursor_position(pos: CursorAnchorPosition) -> Option<CursorPositionUi> {
    match pos {
        CursorAnchorPosition::Before => Some(CursorPositionUi::Before),
        CursorAnchorPosition::After => Some(CursorPositionUi::After),
        _ => None,
    }
}

fn convert_cursor_anchor(anchor: CursorAnchor) -> Option<CursorAnchorUi> {
    match anchor {
        CursorAnchor::UserMessage(a) => Some(CursorAnchorUi::UserMessage {
            message_id: a.message_id.to_string(),
            position: convert_cursor_position(a.position)?,
        }),
        CursorAnchor::AgentMessage(a) => Some(CursorAnchorUi::AgentMessage {
            message_id: a.message_id.to_string(),
            position: convert_cursor_position(a.position)?,
        }),
        CursorAnchor::AgentThought(a) => Some(CursorAnchorUi::AgentThought {
            message_id: a.message_id.to_string(),
            position: convert_cursor_position(a.position)?,
        }),
        CursorAnchor::SessionMessage(a) => Some(CursorAnchorUi::SessionMessage {
            message_id: a.message_id.to_string(),
            position: convert_cursor_position(a.position)?,
        }),
        CursorAnchor::ToolCall(a) => Some(CursorAnchorUi::ToolCall {
            tool_call_id: a.tool_call_id.to_string(),
            position: convert_cursor_position(a.position)?,
        }),
        CursorAnchor::Compaction(a) => Some(CursorAnchorUi::Compaction {
            compaction_id: a.compaction_id.to_string(),
            position: convert_cursor_position(a.position)?,
        }),
        _ => None,
    }
}

fn convert_prompt_suggestion(suggestion: PromptSuggestion) -> Option<PromptSuggestionUi> {
    if suggestion.prompt.is_empty() {
        return None;
    }
    let mut text_parts: Vec<String> = Vec::new();
    let mut resource_labels: Vec<String> = Vec::new();
    let mut resource_files: Vec<PathBuf> = Vec::new();

    for block in &suggestion.prompt {
        match block {
            ContentBlock::Text(t) => {
                text_parts.push(t.text.clone());
            }
            ContentBlock::ResourceLink(link) => {
                let display = link
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let name = link.name.trim();
                        (!name.is_empty()).then_some(name)
                    })
                    .unwrap_or_else(|| link.uri.trim());
                if !display.is_empty() {
                    resource_labels.push(display.to_string());
                }
                let path = link
                    .uri
                    .strip_prefix("file://")
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(display));
                if !path.as_os_str().is_empty() {
                    resource_files.push(path);
                }
            }
            other => {
                if let Some(md) = content_block_to_markdown(other) {
                    text_parts.push(md);
                }
            }
        }
    }

    let label = text_parts.join("").trim().to_string();
    if label.is_empty() && resource_labels.is_empty() {
        return None;
    }

    let raw_blocks = suggestion
        .prompt
        .iter()
        .filter_map(|block| serde_json::to_value(block).ok())
        .collect();

    Some(PromptSuggestionUi {
        label,
        resource_labels,
        resource_files,
        raw_blocks,
    })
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

pub(super) fn convert_config_options(options: Vec<SessionConfigOption>) -> Vec<ConfigOptionUi> {
    let mut converted: Vec<(bool, ConfigOptionUi)> = options
        .into_iter()
        .filter_map(|opt| {
            let category = match &opt.category {
                Some(SessionConfigOptionCategory::Mode) => ConfigCategoryUi::Mode,
                Some(SessionConfigOptionCategory::Model) => ConfigCategoryUi::Model,
                Some(SessionConfigOptionCategory::ModelConfig) => ConfigCategoryUi::ModelConfig,
                Some(SessionConfigOptionCategory::Speed) => ConfigCategoryUi::Speed,
                Some(SessionConfigOptionCategory::ThoughtLevel) => ConfigCategoryUi::ThoughtLevel,
                _ => ConfigCategoryUi::Other,
            };
            let is_model = category == ConfigCategoryUi::Model;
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
                                group
                                    .options
                                    .into_iter()
                                    .map(move |item| ConfigSelectOption {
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
                    category,
                    kind,
                },
            ))
        })
        .collect();

    // Place model selector first while preserving relative order for remaining options.
    converted.sort_by_key(|(is_model, _)| !*is_model);
    converted.into_iter().map(|(_, opt)| opt).collect()
}

pub(super) fn convert_elicitation_request(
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
                                min_length: s.min_length,
                                max_length: s.max_length,
                                format: s.format.as_ref().map(convert_text_format),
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
                        kind: ElicitationFieldKind::Integer {
                            default: i.default,
                            minimum: i.minimum,
                            maximum: i.maximum,
                        },
                    }),
                    ElicitationPropertySchema::Number(n) => Some(ElicitationField {
                        name: name.clone(),
                        label: n.title.clone().unwrap_or_else(|| name.clone()),
                        description: n.description.clone(),
                        required,
                        kind: ElicitationFieldKind::Number {
                            default: n.default,
                            minimum: n.minimum,
                            maximum: n.maximum,
                        },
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
                                    min_items: arr.min_items,
                                    max_items: arr.max_items,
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

pub(super) fn elicitation_decision_to_response(
    decision: ElicitationDecision,
) -> CreateElicitationResponse {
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

pub(super) fn convert_auth_status(state: AuthState, accounts: Vec<AuthAccount>) -> AuthStatusInfo {
    let state = match state {
        AuthState::Authenticated => AuthStateUi::Authenticated,
        AuthState::Unauthenticated => AuthStateUi::Unauthenticated,
        AuthState::NotRequired => AuthStateUi::NotRequired,
        // Per ACP v2 spec, unknown auth states MUST be treated as `unknown`.
        _ => AuthStateUi::Unknown,
    };
    let accounts = accounts
        .into_iter()
        .map(|a| AuthAccountUi {
            label: a.label,
            description: a.description,
            active: a.active,
            name: a.name,
            email: a.email,
            organization: a.organization,
        })
        .collect();
    AuthStatusInfo { state, accounts }
}

pub(super) fn convert_session_status(status: SessionStatus) -> SessionStatusUi {
    match status {
        SessionStatus::Open => SessionStatusUi::Open,
        // Per ACP v2 spec, unknown session statuses MUST be treated as `saved`.
        _ => SessionStatusUi::Saved,
    }
}

pub(super) fn convert_llm_protocol(protocol: LlmProtocol) -> LlmProtocolUi {
    match protocol {
        LlmProtocol::Anthropic => LlmProtocolUi::Anthropic,
        LlmProtocol::OpenAi => LlmProtocolUi::OpenAi,
        LlmProtocol::Azure => LlmProtocolUi::Azure,
        LlmProtocol::Vertex => LlmProtocolUi::Vertex,
        LlmProtocol::Bedrock => LlmProtocolUi::Bedrock,
        LlmProtocol::Other(s) => LlmProtocolUi::Other(s),
        other => LlmProtocolUi::Other(format!("{other:?}")),
    }
}

pub(super) fn llm_protocol_to_wire(protocol: LlmProtocolUi) -> LlmProtocol {
    match protocol {
        LlmProtocolUi::Anthropic => LlmProtocol::Anthropic,
        LlmProtocolUi::OpenAi => LlmProtocol::OpenAi,
        LlmProtocolUi::Azure => LlmProtocol::Azure,
        LlmProtocolUi::Vertex => LlmProtocol::Vertex,
        LlmProtocolUi::Bedrock => LlmProtocol::Bedrock,
        LlmProtocolUi::Other(s) => LlmProtocol::Other(s),
    }
}

pub(super) fn convert_provider_infos(providers: Vec<ProviderInfo>) -> Vec<ProviderInfoUi> {
    providers
        .into_iter()
        .map(|p| ProviderInfoUi {
            provider_id: p.provider_id.to_string(),
            supported: p.supported.into_iter().map(convert_llm_protocol).collect(),
            required: p.required,
            current: p.current.map(|c| ProviderCurrentConfigUi {
                api_type: convert_llm_protocol(c.api_type),
                base_url: c.base_url,
            }),
        })
        .collect()
}
