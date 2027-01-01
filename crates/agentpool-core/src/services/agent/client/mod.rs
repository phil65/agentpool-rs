//! ACP v2 client worker backed by `agent-client-protocol` (`unstable_protocol_v2`).
//! Agents that only speak v1 are translated on the transport, in `v1_compat`.

mod between;
mod convert;
#[cfg(test)]
mod fixture_tests;
mod hooked;
mod hub;
#[cfg(feature = "remote")]
mod remote;
mod terminal_auth;
#[cfg(test)]
mod tests;
mod v1_compat;

use convert::{
    build_fork_session_request, build_new_session_request, build_resume_session_request,
    convert_auth_methods, convert_auth_status, convert_available_commands, convert_config_options,
    convert_elicitation_request, convert_provider_infos, convert_quota_pools, convert_session_info,
    convert_session_status, elicitation_decision_to_response, emit_tool_call_update,
    handle_session_update, llm_protocol_to_wire, permission_subject, register_announced_subagents,
};
use hooked::Hooked;
pub use hooked::{Permit, Permits};
use hub::Hubbed;
pub use hub::{Demand, Hub, Lobby, Start, Wanted, Withdrawn};
pub use terminal_auth::spawn_terminal_auth;
use v1_compat::V1Compat;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v2::schema::{
    AbsolutePath, ArchiveSessionRequest, AuthStatusRequest, AuthStatusUpdateNotification,
    CancelSessionNotification, CancelTerminalRequest, CancelToolCallRequest,
    CancelledPermissionOutcome, ClientAuthCapabilities, ClientCapabilities,
    ClientSessionCapabilities, CommandsCapabilities, CommandsSkillCapabilities,
    CompleteElicitationNotification, ContentBlock, CreateElicitationRequest,
    CreateElicitationResponse, CursorId, DeleteSessionRequest, DisableProviderRequest,
    ElicitationAction, ElicitationCapabilities, ElicitationFormCapabilities, ElicitationScope,
    ElicitationUrlCapabilities, ErrorCode, IdempotencyKey, Implementation, InitializeRequest,
    ListProvidersRequest, ListSessionsRequest, LoginAuthRequest, LogoutAuthRequest,
    MessageMcpNotification, MessageMcpRequest, MessageMcpResponse, PermissionOptionKind,
    PromptSuggestionsCapabilities, QuotaStatusRequest, QuotaStatusUpdateNotification,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionArchiveFilter, SessionConfigOptionValue, SessionId,
    SessionListCursor, SessionOptionsRequest, SessionRewindCapabilities, SessionStatusRequest,
    SessionUpdate, SetProviderRequest, SetSessionTitleRequest, SkillReference,
    TerminalAuthCapabilities, TerminalId, TextContent, UnarchiveSessionRequest,
    UpdateSessionNotification,
};
use agent_client_protocol::v2::{
    ActiveSession, ConnectionTo, InitializeOutcome, Responder, SessionSetup,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, SentRequest, UntypedMessage, V2,
};
use async_channel::{Receiver, Sender};

use super::config::file_to_content_block_async;
use super::mcp_bridge::McpAcpBridge;
use super::messages::{
    AgentEvent, AgentRequest, AuthMethodUi, ConfigOptionUi, ConfigOptionValueUi,
    ElicitationDecision, ElicitationModeUi, FieldPatch, PendingPermission, PermissionCommand,
    PermissionDecision, PermissionOptionUi, PromptCapabilitiesInfo, QuotaPoolUi,
    SessionCapabilitiesInfo, SessionSetupOptions, SessionSummary, SlashCommandUi, Steered,
    Steering, generate_idempotency_key,
};
use super::profiles::AgentLaunchTarget;
#[cfg(feature = "registry")]
use super::registry::{
    current_platform_key, default_cache_dir, fetch_registry, resolve_registry_agent,
};
use crate::services::local_tools_mcp::{
    Approval, ApprovalKind, ApprovalRequest, Approver, LocalToolsMcpServer, McpNotifier,
};
use crate::services::workspace_mcp::WorkspaceMcpServer;
use crate::shared_server::{SharedServer, Wants};

type PendingPermissions = Arc<Mutex<HashMap<u64, Sender<PermissionDecision>>>>;
type PendingElicitations = Arc<Mutex<HashMap<u64, Sender<ElicitationDecision>>>>;

/// The id of a new permission or elicitation request. It is unique across connections, so that a
/// late answer to a request of an ended connection cannot answer one of the next connection.
fn next_request_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Tell the user once per connection when its profile enabled Local tools but the agent
/// cannot be offered them: `agentpool-local` is offered over MCP-over-ACP only.
fn notice_local_tools_unreachable(
    bridge: &McpAcpBridge,
    capabilities: &SessionCapabilitiesInfo,
    event_tx: &Sender<AgentEvent>,
    session_id: &str,
) {
    if capabilities.can_mcp_acp || !bridge.take_local_tools_notice() {
        return;
    }
    emit_for_session(
        event_tx,
        Some(session_id),
        AgentEvent::Notice(
            "Local tools are on for this profile, but this agent does not support \
             MCP-over-ACP (`mcp.acp`), so it was not offered the files and shell of this \
             machine."
                .to_string(),
        ),
    );
}

const LOCAL_ALLOW_ONCE: &str = "agentpool-local:allow-once";
const LOCAL_ALLOW_ALWAYS: &str = "agentpool-local:allow-always";
const LOCAL_DENY: &str = "agentpool-local:deny";

/// Asks the user through the regular permission overlay before an `agentpool-local` write or
/// command. The question shares the id space and pending map of the agent's own
/// `session/request_permission` requests, so `RespondPermission` answers both.
fn local_tools_approver(pending: PendingPermissions, event_tx: Sender<AgentEvent>) -> Approver {
    /// Withdraws an unanswered question when the tool call is dropped (the agent cancelled
    /// its `mcp/message` request, or the connection ended).
    struct Withdraw {
        pending: PendingPermissions,
        event_tx: Sender<AgentEvent>,
        request_id: u64,
        answered: bool,
    }
    impl Drop for Withdraw {
        fn drop(&mut self) {
            if self.answered {
                return;
            }
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.request_id);
            let _ = self.event_tx.try_send(AgentEvent::PermissionCancelled {
                request_id: self.request_id,
            });
        }
    }

    Arc::new(move |request: ApprovalRequest| {
        let pending = pending.clone();
        let event_tx = event_tx.clone();
        let request_id = next_request_id();
        Box::pin(async move {
            let (decision_tx, decision_rx) = async_channel::bounded::<PermissionDecision>(1);
            pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(request_id, decision_tx);
            let always = match request.kind {
                ApprovalKind::Write => "Allow all file writes on this connection",
                ApprovalKind::Command => "Allow all commands on this connection",
            };
            let option = |id: &str, name: &str, is_allow: bool| PermissionOptionUi {
                option_id: id.to_string(),
                name: name.to_string(),
                is_allow,
                allows_once: id == LOCAL_ALLOW_ONCE,
                refuses_once: !is_allow,
            };
            let _ = event_tx.try_send(AgentEvent::PermissionRequested(PendingPermission {
                request_id,
                title: request.title,
                description: Some(request.description),
                tool_call_id: None,
                command: request.command.map(|(command, cwd)| PermissionCommand {
                    command,
                    cwd: Some(cwd),
                }),
                options: vec![
                    option(LOCAL_ALLOW_ONCE, "Allow once", true),
                    option(LOCAL_ALLOW_ALWAYS, always, true),
                    option(LOCAL_DENY, "Deny", false),
                ],
            }));
            let mut guard = Withdraw {
                pending,
                event_tx,
                request_id,
                answered: false,
            };
            let decision = decision_rx.recv().await;
            guard.answered = true;
            match decision {
                Ok(PermissionDecision::Selected(id)) if id == LOCAL_ALLOW_ONCE => Approval::Once,
                Ok(PermissionDecision::Selected(id)) if id == LOCAL_ALLOW_ALWAYS => {
                    Approval::Always
                }
                _ => Approval::Denied,
            }
        })
    })
}

/// An open ACP v2 top-level session handle with its latest cached config & commands.
#[derive(Clone)]
struct ManagedSession {
    handle: ActiveSession<Agent>,
    config_options: Vec<ConfigOptionUi>,
    available_commands: Vec<SlashCommandUi>,
}

/// Mutable per-connection worker state shared across concurrently spawned RPC tasks.
///
/// Never held across `.await` points so the `cmd_rx` dispatcher stays non-blocking.
struct WorkerState {
    sessions: HashMap<String, ManagedSession>,
    default_session_id: Option<String>,
    list_filter_cwd: bool,
    list_show_archived: bool,
    /// Pages of the session list that were loaded.
    list_pages: usize,
    /// Number of the newest request for the session list, and whether it has no answer yet.
    list_request: u64,
    list_pending: bool,
    last_setup: SessionSetupOptions,
}

/// Shared, cheaply-cloneable connection context passed to spawned RPC tasks.
#[derive(Clone)]
struct ConnectionCtx {
    connection: ConnectionTo<Agent>,
    abs_cwd: PathBuf,
    agent_name: String,
    agent_version: Option<String>,
    auth_methods: Vec<AuthMethodUi>,
    capabilities: SessionCapabilitiesInfo,
    routing: Arc<Mutex<SessionRouting>>,
    mcp_bridge: McpAcpBridge,
    event_tx: Sender<AgentEvent>,
    state: Arc<Mutex<WorkerState>>,
}

impl ConnectionCtx {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, WorkerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_routing(&self) -> std::sync::MutexGuard<'_, SessionRouting> {
        self.routing.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ask for the quota, and tell it to the UI unless the agent has sent a newer one meanwhile.
    async fn query_quota(
        &self,
        notifications: &AtomicU64,
    ) -> Result<Vec<QuotaPoolUi>, agent_client_protocol::Error> {
        let revision = notifications.load(Ordering::Relaxed);
        let request = self.connection.send_request(QuotaStatusRequest::new());
        let snapshot = request.block_task().await?;
        let pools = convert_quota_pools(snapshot.pools);
        if notifications.load(Ordering::Relaxed) == revision {
            let event = AgentEvent::QuotaUpdated(pools.clone());
            let _ = self.event_tx.try_send(event);
        }
        Ok(pools)
    }

    fn emit_auth_required(&self, message: Option<String>) {
        let _ = self.event_tx.try_send(AgentEvent::AuthRequired {
            agent_name: self.agent_name.clone(),
            agent_version: self.agent_version.clone(),
            methods: self.auth_methods.clone(),
            message,
        });
    }

    fn register_opened_session(
        &self,
        handle: ActiveSession<Agent>,
        config_options: Vec<ConfigOptionUi>,
        available_commands: Vec<SlashCommandUi>,
    ) -> String {
        let sid = handle.session_id().to_string();
        self.lock_routing().add_root(&sid);
        let mut st = self.lock_state();
        st.sessions.insert(
            sid.clone(),
            ManagedSession {
                handle,
                config_options,
                available_commands,
            },
        );
        st.default_session_id = Some(sid.clone());
        sid
    }

    /// Load the page of the session list at `cursor`, or all pages loaded so far again. A page
    /// belongs to the list it was asked for: it is not loaded while another request is on its way,
    /// and not added if the list was asked for again in the meantime.
    async fn refresh_session_list(&self, cursor: Option<String>) {
        let next_page = cursor.is_some();
        let (filter_cwd, show_archived, pages, request) = {
            let mut st = self.lock_state();
            if next_page && st.list_pending {
                return;
            }
            st.list_pending = true;
            st.list_request += 1;
            let pages = if next_page { 1 } else { st.list_pages };
            (
                st.list_filter_cwd,
                st.list_show_archived,
                pages,
                st.list_request,
            )
        };
        let filter = filter_cwd.then_some(self.abs_cwd.as_path());
        let show_archived = show_archived && self.capabilities.can_archive_session;
        let listed =
            fetch_session_list(&self.connection, filter, cursor, pages, show_archived).await;
        let mut st = self.lock_state();
        if st.list_request == request {
            st.list_pending = false;
        } else if next_page {
            return;
        }
        let Some((sessions, next_cursor)) = listed else {
            return;
        };
        if next_page {
            st.list_pages += 1;
        }
        let _ = self.event_tx.try_send(AgentEvent::SessionsListed {
            sessions,
            next_cursor,
            append: next_page,
        });
    }

    /// Complete a `session/new` or `session/fork` request using an ordered response callback
    /// (`on_receiving_result`) so root routing, session registration, and the corresponding
    /// `Connected`/`SessionCreated` event are recorded *before* any immediately-following
    /// `session/update` notifications are dispatched.
    async fn finish_session_start_ordered<R, F>(
        &self,
        sent: SentRequest<SessionSetup<Agent, R>, V2>,
        on_opened: F,
    ) -> Result<String, agent_client_protocol::Error>
    where
        R: Send + 'static,
        F: FnOnce(&ConnectionCtx, ActiveSession<Agent>, R) -> String + Send + 'static,
    {
        let (tx, rx) = async_channel::bounded(1);
        let ctx = self.clone();
        sent.on_receiving_result(move |result| {
            let mapped = result.map(
                |SessionSetup {
                     session, response, ..
                 }| { on_opened(&ctx, session, response) },
            );
            let _ = tx.try_send(mapped);
            async { Ok(()) }
        })?;
        rx.recv().await.map_err(|_| {
            agent_client_protocol::Error::internal_error()
                .data("connection closed while awaiting session setup response")
        })?
    }

    fn fork_session(
        &self,
        session_id: String,
        fork_cwd: Option<PathBuf>,
        cursor_id: Option<String>,
        setup: SessionSetupOptions,
        delegation_id: Option<u64>,
    ) {
        let tx = self.event_tx.clone();
        let failed = move |error| {
            let event = match delegation_id {
                Some(delegation_id) => AgentEvent::DelegatedSessionFailed {
                    delegation_id,
                    error,
                },
                None => AgentEvent::Error(error),
            };
            let _ = tx.try_send(event);
        };
        if !self.capabilities.can_fork_session {
            failed("This ACP v2 agent does not advertise session.fork support.".to_string());
            return;
        }
        if delegation_id.is_none() {
            self.lock_state().last_setup = setup.clone();
        }
        let task_ctx = self.clone();
        let _ = self.connection.spawn(async move {
            let target_cwd = match fork_cwd {
                Some(p) => smol::unblock(move || std::fs::canonicalize(&p).unwrap_or(p)).await,
                None => task_ctx.abs_cwd.clone(),
            };
            let req = build_fork_session_request(
                &session_id,
                &target_cwd,
                cursor_id.as_deref(),
                &setup,
                &task_ctx.capabilities,
                &task_ctx.mcp_bridge,
            );

            let forked_cwd = target_cwd.clone();
            match task_ctx
                .finish_session_start_ordered(
                    task_ctx.connection.fork_session_from(req).start_session(),
                    move |ctx, forked, response| {
                        let config_options = convert_config_options(response.config_options);
                        let available_commands =
                            convert_available_commands(response.available_commands);
                        let sid = ctx.register_opened_session(
                            forked,
                            config_options.clone(),
                            available_commands.clone(),
                        );
                        let _ = ctx.event_tx.try_send(AgentEvent::SessionCreated {
                            session_id: sid.clone(),
                            cwd: Some(forked_cwd),
                            config_options,
                            available_commands,
                            delegation_id,
                        });
                        sid
                    },
                )
                .await
            {
                Ok(_) => {
                    task_ctx.refresh_session_list(None).await;
                }
                Err(err) if err.code == ErrorCode::AuthRequired => {
                    task_ctx.emit_auth_required(Some(err.message));
                }
                Err(err) => {
                    failed(format!("Failed to fork session `{session_id}`: {err}"));
                }
            }
            Ok(())
        });
    }

    async fn ensure_replacement_session_if_empty(&self) {
        let (is_empty, setup) = {
            let st = self.lock_state();
            (st.sessions.is_empty(), st.last_setup.clone())
        };
        if !is_empty {
            return;
        }
        let replacement_cwd = self.abs_cwd.clone();
        let _ = self
            .finish_session_start_ordered(
                self.connection
                    .build_session_from(build_new_session_request(
                        &self.abs_cwd,
                        &setup,
                        &self.capabilities,
                        &self.mcp_bridge,
                    ))
                    .start_session(),
                move |ctx, new_session, response| {
                    let config_options = convert_config_options(response.config_options);
                    let available_commands =
                        convert_available_commands(response.available_commands);
                    let sid = ctx.register_opened_session(
                        new_session,
                        config_options.clone(),
                        available_commands.clone(),
                    );
                    let _ = ctx.event_tx.try_send(AgentEvent::SessionCreated {
                        session_id: sid.clone(),
                        cwd: Some(replacement_cwd),
                        config_options,
                        available_commands,
                        delegation_id: None,
                    });
                    sid
                },
            )
            .await;
    }
}

/// Generous upper bound for waiting on an ACP v2 agent's `initialize` response before
/// failing with an actionable error so a hung or non-ACP command cannot wedge a connection.
///
/// `npx` and `uvx` download the agent within this time at its first start, which takes minutes
/// on a slow connection. Until then the user can cancel.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Close drained session handles concurrently with a short timeout so `Disconnect`
/// or `Reconnect` never hangs against a wedged agent.
async fn close_sessions_bounded(handles: Vec<ActiveSession<Agent>>) {
    if handles.is_empty() {
        return;
    }
    let close_all = futures_util::future::join_all(
        handles
            .into_iter()
            .map(|handle| async move { handle.close().block_task().await }),
    );
    smol::future::race(
        async {
            close_all.await;
        },
        async {
            smol::Timer::after(Duration::from_millis(500)).await;
        },
    )
    .await;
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

/// The events one `session/update` notification sends: a root session's updates wrapped in
/// `SessionEvent`, an announced subagent's also in `SubagentEvent`, session info updates
/// unwrapped (also for sessions no root owns), anything else of an unknown session dropped.
fn route_session_update(
    routing: &Mutex<SessionRouting>,
    notification: UpdateSessionNotification,
    send: &mut impl FnMut(AgentEvent),
) {
    let sid = notification.session_id.0.as_ref();
    let is_info_update = matches!(notification.update, SessionUpdate::SessionInfoUpdate(_));

    let target = {
        let mut route = routing.lock().unwrap_or_else(|e| e.into_inner());
        let resolved = route.resolve(sid);
        if let Some((ref root_sid, _)) = resolved {
            route.register_subagents_for_root(root_sid, &notification.update);
        }
        resolved
    };

    match target {
        Some((root_sid, true)) => {
            handle_session_update(sid, notification.update, &mut |ev| {
                send(AgentEvent::SessionEvent {
                    session_id: root_sid.clone(),
                    event: Box::new(AgentEvent::SubagentEvent {
                        session_id: sid.to_string(),
                        event: Box::new(ev),
                    }),
                });
            });
        }
        Some((root_sid, false)) if !is_info_update => {
            handle_session_update(sid, notification.update, &mut |ev| {
                send(AgentEvent::SessionEvent {
                    session_id: root_sid.clone(),
                    event: Box::new(ev),
                });
            });
        }
        _ if is_info_update => handle_session_update(sid, notification.update, send),
        _ => {}
    }
}

/// The events a `session/request_permission` sends before the user answers: the subject's
/// tool call update first (ACP v2: its fields update the call before the prompt shows; a
/// subagent's goes to the subagent's transcript), then the prompt itself. `target` is the
/// requesting session's `(root, is_subagent)` from [`SessionRouting::resolve`].
fn permission_request_events(
    request: RequestPermissionRequest,
    request_id: u64,
    target: Option<&(String, bool)>,
) -> Vec<AgentEvent> {
    let for_root = |event: AgentEvent| match target {
        Some((root, _)) => AgentEvent::SessionEvent {
            session_id: root.clone(),
            event: Box::new(event),
        },
        None => event,
    };
    let mut events = Vec::new();
    let subject = permission_subject(request.subject.as_ref(), request.description.clone());
    let tool_call_id = subject
        .tool_call
        .as_ref()
        .map(|tc| tc.tool_call_id.to_string());
    if let Some(tool_call) = subject.tool_call {
        emit_tool_call_update(tool_call, &mut |ev| match target {
            Some((_, true)) => events.push(for_root(AgentEvent::SubagentEvent {
                session_id: request.session_id.0.to_string(),
                event: Box::new(ev),
            })),
            _ => events.push(for_root(ev)),
        });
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
            allows_once: matches!(opt.kind, PermissionOptionKind::AllowOnce),
            refuses_once: matches!(opt.kind, PermissionOptionKind::RejectOnce),
        })
        .collect();
    events.push(for_root(AgentEvent::PermissionRequested(
        PendingPermission {
            request_id,
            title: request.title,
            description: subject.description,
            options,
            tool_call_id,
            command: subject.command,
        },
    )));
    events
}

/// An extension of ACP that several agents share.
const STEERING_METHOD: &str = "_session/steering";

const NOT_CONNECTED: &str =
    "Not connected to an ACP v2 agent. Select an agent or enter a command and click Connect.";

/// Reject a prompt for a session that is closed or was never loaded.
fn reject_for_closed_session(
    event_tx: &Sender<AgentEvent>,
    sid: &str,
    blocks: &[ContentBlock],
    fallback_content: String,
    requested_key: Option<String>,
) {
    emit_for_session(
        event_tx,
        Some(sid),
        AgentEvent::PromptRejected {
            error: "This session is not loaded. Wait until it is, or open it again.".to_string(),
            idempotency_key: requested_key.unwrap_or_else(generate_idempotency_key),
            fallback_content,
            raw_blocks: blocks_to_json(blocks),
        },
    );
}

/// The content blocks of a prompt from the composer: skills, text, then attached files.
async fn prompt_content_blocks(
    content: &str,
    files: Vec<PathBuf>,
    skills: Vec<String>,
    caps: &PromptCapabilitiesInfo,
) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    for skill in skills {
        let name = skill.trim();
        if !name.is_empty() {
            blocks.push(ContentBlock::Skill(SkillReference::new(name.to_string())));
        }
    }
    if !content.is_empty() || blocks.is_empty() {
        blocks.push(ContentBlock::Text(TextContent::new(content)));
    }
    for path in files {
        blocks.push(file_to_content_block_async(path, caps.clone()).await);
    }
    blocks
}

/// The blocks as sent with [`AgentEvent::PromptRejected`], so the prompt can be sent again.
fn blocks_to_json(blocks: &[ContentBlock]) -> Vec<serde_json::Value> {
    blocks
        .iter()
        .filter_map(|b| serde_json::to_value(b).ok())
        .collect()
}

fn blocks_of_json(blocks: Vec<serde_json::Value>) -> Vec<ContentBlock> {
    let blocks = blocks.into_iter();
    blocks
        .filter_map(|block| serde_json::from_value(block).ok())
        .collect()
}

fn cannot_answer() -> agent_client_protocol::Error {
    agent_client_protocol::Error::new(ErrorCode::InternalError, "Nobody can answer this here.")
}

/// Submit `blocks` with an ACP v2 `IdempotencyKey` (reusing `requested_key` on retry, or
/// generating a fresh key) so transient failures can be retried safely without duplicating turns.
async fn dispatch_prompt_blocks_with_idempotency(
    task_ctx: &ConnectionCtx,
    sid: &str,
    active: &ActiveSession<Agent>,
    blocks: Vec<ContentBlock>,
    fallback_content: String,
    requested_key: Option<String>,
) {
    let key_str = requested_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty() && k.chars().count() <= IdempotencyKey::MAX_LENGTH)
        .unwrap_or_else(generate_idempotency_key);
    let raw_blocks_for_retry = blocks_to_json(&blocks);

    let send_res = match IdempotencyKey::new(key_str.as_str()) {
        Ok(key) => {
            active
                .send_prompt_blocks_with_key(blocks, key)
                .block_task()
                .await
        }
        Err(_) => active.send_prompt_blocks(blocks).block_task().await,
    };

    // In ACP v2, `session/prompt` returns once accepted with the canonical `message_id`;
    // output and idle completion arrive asynchronously via `session/update`.
    match send_res {
        Ok(resp) => {
            emit_for_session(
                &task_ctx.event_tx,
                Some(sid),
                AgentEvent::PromptAccepted {
                    message_id: resp.message_id.to_string(),
                },
            );
        }
        Err(err) if err.code == ErrorCode::AuthRequired => {
            task_ctx.emit_auth_required(Some(err.message));
        }
        Err(err) if err.code == ErrorCode::RequestCancelled => {
            emit_for_session(
                &task_ctx.event_tx,
                Some(sid),
                AgentEvent::PromptRejected {
                    error: "Prompt cancelled before insertion.".to_string(),
                    idempotency_key: key_str,
                    fallback_content,
                    raw_blocks: raw_blocks_for_retry,
                },
            );
        }
        Err(err) => {
            emit_for_session(
                &task_ctx.event_tx,
                Some(sid),
                AgentEvent::PromptRejected {
                    error: format!("Prompt rejected: {err}"),
                    idempotency_key: key_str,
                    fallback_content,
                    raw_blocks: raw_blocks_for_retry,
                },
            );
        }
    }
}

/// Bring `blocks` into the turn of `active` in the way the agent has for it.
async fn steer(
    ctx: &ConnectionCtx,
    active: &ActiveSession<Agent>,
    blocks: Vec<ContentBlock>,
) -> Result<Steered, String> {
    match ctx.capabilities.steering {
        None => Err(format!(
            "{} takes no prompts into a running turn",
            ctx.agent_name
        )),
        Some(Steering::Extension) => {
            let params = serde_json::json!({
                "sessionId": active.session_id(),
                "prompt": blocks,
                "_meta": { "steering": { "idleBehavior": "promptRequired" } },
            });
            let request = UntypedMessage::new(STEERING_METHOD, params);
            let request = request.map_err(|err| err.to_string())?;
            let sent = ctx.connection.send_request(request);
            let answer = sent.block_task().await.map_err(|err| err.to_string())?;
            match answer["outcome"].as_str() {
                Some("injected") => Ok(Steered::Injected),
                Some("promptRequired") => Ok(Steered::NoTurn),
                _ => Err(format!("the agent answered {answer}")),
            }
        }
        Some(Steering::Prompt) => {
            // Answered once the prompt is in the turn, or has begun one of its own.
            let sent = active.send_prompt_blocks(blocks).block_task().await;
            let steered = sent.map(|_| Steered::Injected);
            steered.map_err(|err| err.to_string())
        }
    }
}

/// How the agent that answered `initialize` takes prompts into a running turn.
fn steering_of(answer: &serde_json::Value) -> Option<Steering> {
    // Tells nothing in v2, where any prompt during a turn steers.
    const CLAUDE: &str = "@agentclientprotocol/claude-agent-acp";
    match answer["_meta"]["steering"]["supported"].as_bool() {
        Some(true) => Some(Steering::Extension),
        Some(false) => None,
        None => (answer["info"]["name"] == CLAUDE).then_some(Steering::Prompt),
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

#[allow(clippy::large_enum_variant)]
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
    run_acp_worker_with_workspace_mcp(request_rx, event_tx, None).await;
}

/// Long-running ACP v2 worker optionally wired to the built-in in-process
/// `agentpool-workspace` MCP server for zero-socket MCP-over-ACP dispatch.
pub async fn run_acp_worker_with_workspace_mcp(
    request_rx: Receiver<AgentRequest>,
    event_tx: Sender<AgentEvent>,
    workspace_mcp: Option<WorkspaceMcpServer>,
) {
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

        match run_single_connection(
            target,
            cwd,
            setup,
            workspace_mcp.clone(),
            &request_rx,
            &event_tx,
        )
        .await
        {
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
            AgentRequest::Prompt {
                session_id,
                content,
                files,
                skills,
            } => {
                let blocks =
                    prompt_content_blocks(&content, files, skills, &Default::default()).await;
                emit_for_session(
                    event_tx,
                    session_id.as_deref(),
                    AgentEvent::PromptRejected {
                        error: NOT_CONNECTED.to_string(),
                        idempotency_key: generate_idempotency_key(),
                        fallback_content: content,
                        raw_blocks: blocks_to_json(&blocks),
                    },
                );
            }
            AgentRequest::PromptBlocks {
                session_id,
                fallback_content,
                raw_blocks,
                idempotency_key,
            } => {
                emit_for_session(
                    event_tx,
                    session_id.as_deref(),
                    AgentEvent::PromptRejected {
                        error: NOT_CONNECTED.to_string(),
                        idempotency_key: idempotency_key.unwrap_or_else(generate_idempotency_key),
                        fallback_content,
                        raw_blocks,
                    },
                );
            }
            AgentRequest::Disconnect
            | AgentRequest::Authenticate { .. }
            | AgentRequest::RetrySession
            | AgentRequest::Logout
            | AgentRequest::QueryAuthStatus
            | AgentRequest::QueryQuota { .. }
            | AgentRequest::QuerySessionStatus { .. }
            | AgentRequest::QuerySessionOptions { .. }
            | AgentRequest::ListProviders
            | AgentRequest::SetProvider { .. }
            | AgentRequest::DisableProvider { .. }
            | AgentRequest::Steer { .. }
            | AgentRequest::Cancel { .. }
            | AgentRequest::CancelSubagent { .. }
            | AgentRequest::CancelToolCall { .. }
            | AgentRequest::CancelTerminal { .. }
            | AgentRequest::NewSession { .. }
            | AgentRequest::CloseSession { .. }
            | AgentRequest::ListSessions { .. }
            | AgentRequest::ResumeSession { .. }
            | AgentRequest::DelegatedFork { .. }
            | AgentRequest::ForkSession { .. }
            | AgentRequest::RewindSession { .. }
            | AgentRequest::SetSessionTitle { .. }
            | AgentRequest::ArchiveSession { .. }
            | AgentRequest::UnarchiveSession { .. }
            | AgentRequest::DeleteSession { .. }
            | AgentRequest::SetConfigOption { .. }
            | AgentRequest::RespondPermission { .. }
            | AgentRequest::RespondElicitation { .. }
            | AgentRequest::CannotAnswer { .. } => {}
        }
    }
    None
}

/// Replace the SDK's bare "broken pipe" error with an actionable one.
///
/// An agent that exits before we write to it (e.g. it rejects an unknown flag) makes the
/// first write fail; the SDK then returns that I/O error and drops the agent's stderr, so
/// neither the `AgentStderr` events nor the error say why it exited.
/// Upstream: <https://github.com/agentclientprotocol/rust-sdk/issues/531>; drop this once fixed.
fn explain_agent_exit(err: anyhow::Error, command: &str) -> anyhow::Error {
    let detail = format!("{err:#}");
    let broken_pipe = [
        "Broken pipe",
        "os error 32",
        "os error 232",
        "pipe is being closed",
    ]
    .iter()
    .any(|needle| detail.contains(needle));
    if !broken_pipe {
        return err;
    }
    anyhow::anyhow!(
        "The agent process exited right after it was started or while we were writing to it, \
         so its output was lost. Run `{command}` in a terminal to see why. ({detail})"
    )
}

/// The connection to an agent of the shared server for the profile file `agents`.
fn shared_transport(
    agents: &Path,
    agent: String,
) -> anyhow::Result<impl ConnectTo<Client> + use<>> {
    let server = SharedServer::find(agents);
    let server = server.ok_or_else(|| anyhow::anyhow!("The shared server is gone."))?;
    let stream = smol::Async::new(server.connect_for(Wants::Agent(agent))?)?;
    let (read, write) = smol::io::split(stream);
    Ok(ByteStreams::new(write, read))
}

async fn run_single_connection(
    target: AgentLaunchTarget,
    cwd: PathBuf,
    setup: SessionSetupOptions,
    workspace_mcp: Option<WorkspaceMcpServer>,
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
) -> anyhow::Result<ConnectionExit> {
    #[allow(unused_mut)]
    let mut deferred_requests: VecDeque<AgentRequest> = VecDeque::new();
    let mut setup = setup;
    let resolved_target = match target {
        AgentLaunchTarget::Shared { agents, agent, .. } => {
            let label = format!("{agent} on the shared server");
            let transport = smol::unblock(move || shared_transport(&agents, agent)).await?;
            setup.joins_only = true;
            return run_connection_with_transport_and_bridge_with_options(
                transport,
                &label,
                Vec::new(),
                cwd,
                setup,
                McpAcpBridge::new(),
                request_rx,
                event_tx,
                INITIALIZE_TIMEOUT,
                deferred_requests,
            )
            .await;
        }
        #[cfg(feature = "registry")]
        AgentLaunchTarget::Registry {
            name,
            registry_id,
            env,
            extra_args,
        } => {
            let _ = event_tx.try_send(AgentEvent::Connecting {
                command: format!("{name} (resolving from ACP Registry...)"),
            });
            let resolve_fut = smol::unblock(move || -> anyhow::Result<AgentLaunchTarget> {
                let cache_dir = default_cache_dir();
                let mut index = fetch_registry(&cache_dir, false)?;
                let mut found = index.agents.iter().find(|a| a.id == registry_id).cloned();
                if found.is_none() {
                    // Retry with a forced refresh in case the agent was newly added to the registry.
                    index = fetch_registry(&cache_dir, true)?;
                    found = index.agents.iter().find(|a| a.id == registry_id).cloned();
                }
                let Some(agent) = found else {
                    anyhow::bail!(
                        "ACP Registry agent `{registry_id}` was not found in the official registry."
                    );
                };
                let platform = current_platform_key();
                // Fail with an install hint instead of a bare spawn error.
                if let Some(runner) = agent.missing_package_runner(&platform) {
                    anyhow::bail!(runner.missing_message(&agent.name));
                }
                let resolved = resolve_registry_agent(&agent, &env, &cache_dir, &platform)?;
                Ok(resolved.with_extra_args(extra_args))
            });
            futures_util::pin_mut!(resolve_fut);
            let resolved = loop {
                enum ResolveStep {
                    Done(anyhow::Result<AgentLaunchTarget>),
                    Request(Result<AgentRequest, async_channel::RecvError>),
                }
                let step = smol::future::race(
                    async { ResolveStep::Done((&mut resolve_fut).await) },
                    async { ResolveStep::Request(request_rx.recv().await) },
                )
                .await;
                match step {
                    ResolveStep::Done(res) => break res?,
                    ResolveStep::Request(Err(_)) => return Ok(ConnectionExit::Shutdown),
                    ResolveStep::Request(Ok(AgentRequest::Disconnect)) => {
                        return Ok(ConnectionExit::Disconnected);
                    }
                    ResolveStep::Request(Ok(AgentRequest::Connect { target, cwd, setup })) => {
                        return Ok(ConnectionExit::Reconnect { target, cwd, setup });
                    }
                    ResolveStep::Request(Ok(other)) => {
                        deferred_requests.push_back(other);
                    }
                }
            };
            let _ = event_tx.try_send(AgentEvent::Connecting {
                command: resolved.display_label(),
            });
            resolved
        }
        #[cfg(not(feature = "registry"))]
        AgentLaunchTarget::Registry { name, .. } => {
            anyhow::bail!(
                "Launching ACP Registry agent `{name}` requires the `registry` feature of `agentpool-core`."
            );
        }
        other => other,
    };

    let bridge = McpAcpBridge::with_workspace_mcp(workspace_mcp);
    match resolved_target {
        #[cfg(feature = "remote")]
        AgentLaunchTarget::Remote {
            url,
            bearer_token,
            headers,
            ..
        } => {
            let transport =
                remote::build_remote_transport(&url, bearer_token.as_deref(), &headers)?;
            run_connection_with_transport_and_bridge_with_options(
                transport,
                &url,
                Vec::new(),
                cwd,
                setup,
                bridge,
                request_rx,
                event_tx,
                INITIALIZE_TIMEOUT,
                deferred_requests,
            )
            .await
        }
        #[cfg(not(feature = "remote"))]
        AgentLaunchTarget::Remote { url, .. } => {
            anyhow::bail!(
                "Connecting to remote ACP agent `{url}` requires the `remote` feature of `agentpool-core`."
            );
        }
        #[cfg(feature = "remote")]
        AgentLaunchTarget::CommandLine(cmd) if super::profiles::is_remote_acp_url(&cmd) => {
            let url = cmd.trim().to_string();
            let empty_headers = std::collections::BTreeMap::new();
            let transport = remote::build_remote_transport(&url, None, &empty_headers)?;
            run_connection_with_transport_and_bridge_with_options(
                transport,
                &url,
                Vec::new(),
                cwd,
                setup,
                bridge,
                request_rx,
                event_tx,
                INITIALIZE_TIMEOUT,
                deferred_requests,
            )
            .await
        }
        #[cfg(not(feature = "remote"))]
        AgentLaunchTarget::CommandLine(cmd) if super::profiles::is_remote_acp_url(&cmd) => {
            anyhow::bail!(
                "Connecting to remote ACP agent `{}` requires the `remote` feature of `agentpool-core`.",
                cmd.trim()
            );
        }
        other => {
            // Agents report startup failures (missing API key, broken install, bad flag) on
            // stderr; without forwarding it a failed launch only shows up as "disconnected".
            let stderr_tx = event_tx.clone();
            let agent = other.to_acp_agent()?.with_debug(move |line, direction| {
                if direction == agent_client_protocol::LineDirection::Stderr {
                    tracing::debug!(target: "agent_stderr", "{line}");
                    let _ = stderr_tx.try_send(AgentEvent::AgentStderr(line.to_string()));
                }
            });
            let base_command = other.base_command();
            let extra_env = other.env_pairs();
            run_connection_with_transport_and_bridge_with_options(
                agent,
                &base_command,
                extra_env,
                cwd,
                setup,
                bridge,
                request_rx,
                event_tx,
                INITIALIZE_TIMEOUT,
                deferred_requests,
            )
            .await
            .map_err(|err| explain_agent_exit(err, &base_command))
        }
    }
}

/// Core ACP v2 connection loop generic over any [`ConnectTo<Client>`] transport
/// (subprocess `AcpAgent` in production, or in-process `Channel` in tests).
#[cfg(test)]
async fn run_connection_with_transport<T: ConnectTo<Client>>(
    transport: T,
    base_command: &str,
    extra_env: Vec<(String, String)>,
    cwd: PathBuf,
    initial_setup: SessionSetupOptions,
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
) -> anyhow::Result<ConnectionExit> {
    run_connection_with_transport_and_bridge_with_options(
        transport,
        base_command,
        extra_env,
        cwd,
        initial_setup,
        McpAcpBridge::new(),
        request_rx,
        event_tx,
        INITIALIZE_TIMEOUT,
        VecDeque::new(),
    )
    .await
}

#[cfg(test)]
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
    run_connection_with_transport_and_bridge_with_options(
        transport,
        base_command,
        extra_env,
        cwd,
        initial_setup,
        mcp_bridge,
        request_rx,
        event_tx,
        INITIALIZE_TIMEOUT,
        VecDeque::new(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_connection_with_transport_and_bridge_with_options<T: ConnectTo<Client>>(
    transport: T,
    base_command: &str,
    extra_env: Vec<(String, String)>,
    cwd: PathBuf,
    initial_setup: SessionSetupOptions,
    mcp_bridge: McpAcpBridge,
    request_rx: &Receiver<AgentRequest>,
    event_tx: &Sender<AgentEvent>,
    initialize_timeout: Duration,
    initial_deferred: VecDeque<AgentRequest>,
) -> anyhow::Result<ConnectionExit> {
    let base_command = base_command.to_string();
    let abs_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);

    let pending_permissions: PendingPermissions = Arc::new(Mutex::new(HashMap::new()));
    let pending_elicitations: PendingElicitations = Arc::new(Mutex::new(HashMap::new()));
    let routing: Arc<Mutex<SessionRouting>> = Arc::new(Mutex::new(SessionRouting::default()));

    let notif_tx = event_tx.clone();
    let notif_routing = routing.clone();
    let perm_tx = event_tx.clone();
    let perm_routing = routing.clone();
    let perm_map = pending_permissions.clone();
    let elicit_tx = event_tx.clone();
    let elicit_routing = routing.clone();
    let elicit_complete_tx = event_tx.clone();
    let auth_status_tx = event_tx.clone();
    let quota_tx = event_tx.clone();
    let quota_notifications = Arc::new(AtomicU64::new(0));
    let quota_notifications_cb = Arc::clone(&quota_notifications);
    let elicit_map = pending_elicitations.clone();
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
    // A connection-level switch (the profile's `local_tools`): every session of this
    // connection is offered the server (see `append_local_tools`).
    if initial_setup.local_tools {
        let server = if initial_setup.local_tools_trust_agent {
            LocalToolsMcpServer::without_approval()
        } else {
            LocalToolsMcpServer::new(local_tools_approver(
                pending_permissions.clone(),
                event_tx.clone(),
            ))
        };
        let dirs = &initial_setup.additional_directories;
        server.add_roots(std::iter::once(&abs_cwd).chain(dirs).map(PathBuf::as_path));
        mcp_bridge.set_local_tools(server);
    }

    let hooks = initial_setup.hooks.as_deref().cloned();
    // A server asks for quota and opens sessions on demand. Only the interactive client
    // needs quota on startup and a replacement after deleting its last session.
    let interactive = initial_setup.hub.is_none();
    let transport = Hubbed {
        transport: Hooked {
            transport: V1Compat(transport, hooks.as_ref().and_then(|h| h.wire.clone())),
            hooks: hooks.map(|hooks| hooks.or_name(&base_command)),
        },
        hub: initial_setup.hub.clone(),
    };
    let result = Client
        .v2()
        .name("agentpool-rs")
        .on_receive_notification(
            async move |notification: UpdateSessionNotification, _cx: ConnectionTo<Agent>| {
                route_session_update(&notif_routing, notification, &mut |ev| {
                    let _ = notif_tx.try_send(ev);
                });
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
        .on_receive_notification(
            async move |notification: AuthStatusUpdateNotification, _cx: ConnectionTo<Agent>| {
                let status = convert_auth_status(notification.state, notification.accounts);
                let _ = auth_status_tx.try_send(AgentEvent::AuthStatusUpdated(status));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_notification(
            async move |notification: QuotaStatusUpdateNotification, _cx: ConnectionTo<Agent>| {
                quota_notifications_cb.fetch_add(1, Ordering::Relaxed);
                let _ = quota_tx.try_send(AgentEvent::QuotaUpdated(convert_quota_pools(
                    notification.pools,
                )));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest,
                        responder: Responder<RequestPermissionResponse>,
                        connection: ConnectionTo<Agent>| {
                let request_id = next_request_id();
                let (decision_tx, decision_rx) = async_channel::bounded::<PermissionDecision>(1);

                if let Ok(mut guard) = perm_map.lock() {
                    guard.insert(request_id, decision_tx);
                }

                let perm_target = {
                    let route = perm_routing.lock().unwrap_or_else(|e| e.into_inner());
                    route.resolve(&request.session_id.0)
                };
                let perm_root_sid = perm_target.as_ref().map(|(root, _)| root.clone());
                for ev in permission_request_events(request, request_id, perm_target.as_ref()) {
                    let _ = perm_tx.try_send(ev);
                }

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
                        WaitOutcome::User(Err(_)) => responder.respond_with_error(cannot_answer()),
                        WaitOutcome::User(Ok(PermissionDecision::Cancelled)) => {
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
                let request_id = next_request_id();
                let Some(pending) = convert_elicitation_request(request_id, &request) else {
                    return responder.respond(CreateElicitationResponse::new(
                        ElicitationAction::Decline,
                    ));
                };

                let is_form = matches!(pending.mode, ElicitationModeUi::Form { .. });
                let elicit_root_sid = match request.scope() {
                    ElicitationScope::Session(scope) => {
                        let route = elicit_routing.lock().unwrap_or_else(|e| e.into_inner());
                        route
                            .resolve(scope.session_id.0.as_ref())
                            .map(|(root, _)| root)
                    }
                    ElicitationScope::Request(_) => None,
                    _ => None,
                };

                let (decision_tx, decision_rx) = async_channel::bounded::<ElicitationDecision>(1);
                if let Ok(mut guard) = elicit_map.lock() {
                    guard.insert(request_id, decision_tx);
                }

                emit_for_session(
                    &elicit_tx,
                    elicit_root_sid.as_deref(),
                    AgentEvent::ElicitationRequested(pending),
                );

                let elicit_map_cleanup = elicit_map.clone();
                let elicit_cancel_tx = elicit_tx.clone();
                let elicit_cancel_root = elicit_root_sid;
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
                            emit_for_session(
                                &elicit_cancel_tx,
                                elicit_cancel_root.as_deref(),
                                AgentEvent::ElicitationCancelled { request_id },
                            );
                            responder.respond_with_error(
                                agent_client_protocol::Error::request_cancelled(),
                            )
                        }
                        WaitOutcome::User(Err(_)) => responder.respond_with_error(cannot_answer()),
                        WaitOutcome::User(Ok(decision)) => {
                            responder.respond(elicitation_decision_to_response(decision, is_form))
                        }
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
                // MCP notifications about this request (e.g. progress while it waits for
                // the user's approval) go back to the agent as `mcp/message` notifications.
                let notifier: McpNotifier = {
                    let connection = connection.clone();
                    let server_id = request.server_id.clone();
                    let request_id = request.request_id.clone();
                    Arc::new(move |method: &str, params: serde_json::Map<String, serde_json::Value>| {
                        let _ = connection.send_notification(
                            MessageMcpNotification::new(
                                server_id.clone(),
                                request_id.clone(),
                                method,
                            )
                            .params(params),
                        );
                    })
                };
                connection.spawn(async move {
                    let server_id = request.server_id.to_string();
                    let method = request.method.clone();
                    let cancelled = responder.cancellation();
                    let outcome = smol::future::race(
                        async {
                            Some(
                                bridge
                                    .handle_request_with_notifier(request, Some(notifier))
                                    .await,
                            )
                        },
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
                Implementation::new("agentpool-rs", env!("CARGO_PKG_VERSION")),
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
                            .rewind(SessionRewindCapabilities::new())
                            .commands(
                                CommandsCapabilities::new()
                                    .skill(CommandsSkillCapabilities::new()),
                            ),
                    ),
            );
            let init_fut = connection.send_initialize(init_req).block_task();
            futures_util::pin_mut!(init_fut);
            let mut init_timer = smol::Timer::after(initialize_timeout);
            let mut deferred_requests: VecDeque<AgentRequest> = initial_deferred;
            let init_outcome = loop {
                enum InitStep {
                    Done(Result<InitializeOutcome, agent_client_protocol::Error>),
                    Request(Result<AgentRequest, async_channel::RecvError>),
                    TimedOut,
                }

                let step = smol::future::race(
                    smol::future::race(
                        async { InitStep::Done((&mut init_fut).await) },
                        async { InitStep::Request(cmd_rx.recv().await) },
                    ),
                    async {
                        (&mut init_timer).await;
                        InitStep::TimedOut
                    },
                )
                .await;

                match step {
                    InitStep::Done(res) => break res?,
                    InitStep::TimedOut => {
                        return Err(agent_client_protocol::Error::internal_error().data(format!(
                            "Timed out waiting for agent `{base_command}` to answer ACP initialize after {}s.",
                            initialize_timeout.as_secs()
                        )));
                    }
                    InitStep::Request(Err(_)) => {
                        if let Ok(mut slot) = exit_slot_inner.lock() {
                            *slot = Some(ConnectionExit::Shutdown);
                        }
                        return Ok(());
                    }
                    InitStep::Request(Ok(AgentRequest::Disconnect)) => {
                        if let Ok(mut slot) = exit_slot_inner.lock() {
                            *slot = Some(ConnectionExit::Disconnected);
                        }
                        return Ok(());
                    }
                    InitStep::Request(Ok(AgentRequest::Connect { target, cwd, setup })) => {
                        if let Ok(mut slot) = exit_slot_inner.lock() {
                            *slot = Some(ConnectionExit::Reconnect { target, cwd, setup });
                        }
                        return Ok(());
                    }
                    InitStep::Request(Ok(other)) => {
                        deferred_requests.push_back(other);
                    }
                }
            };
            let InitializeOutcome::Initialized(init_resp) = init_outcome else {
                return Err(agent_client_protocol::Error::invalid_params()
                    .data("agent supports neither ACP v2 nor v1"));
            };
            let mut steering = None;
            if let Ok(answer) = serde_json::to_value(&init_resp) {
                steering = steering_of(&answer);
                let _ = cmd_tx.try_send(AgentEvent::Described(answer));
            }

            let Some(session_caps) = init_resp.capabilities.session.as_ref() else {
                return Err(agent_client_protocol::Error::invalid_params()
                    .data("agent did not advertise ACP v2 session capabilities"));
            };

            let capabilities = SessionCapabilitiesInfo {
                can_delete_session: session_caps.delete.is_some(),
                can_fork_session: session_caps.fork.is_some(),
                can_resume_session: !v1_compat::cannot_resume(session_caps.meta.as_ref()),
                can_set_title: session_caps.title.is_some(),
                can_archive_session: session_caps.archive.is_some(),
                can_session_status: session_caps.status.is_some(),
                can_session_options: session_caps.options.is_some(),
                can_auth_status: init_resp
                    .capabilities
                    .auth
                    .as_ref()
                    .and_then(|a| a.status.as_ref())
                    .is_some(),
                can_quota: init_resp.capabilities.quota.is_some(),
                can_llm_providers: init_resp.capabilities.providers.is_some(),
                can_additional_directories: session_caps.additional_directories.is_some(),
                can_system_prompt: session_caps.system_prompt.is_some(),
                can_system_prompt_override: session_caps
                    .system_prompt
                    .as_ref()
                    .and_then(|sp| sp.mode.as_ref())
                    .and_then(|m| m.override_.as_ref())
                    .is_some(),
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
                steering,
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

            // 2. Build shared worker context and spawn initial v2 session creation so
            //    even an elicitation/permission sent mid-`session/new` can be answered
            //    immediately via the non-blocking `cmd_rx` loop below.
            let defer_initial_session = initial_setup.joins_only
                || initial_setup.defer_initial_session && capabilities.can_session_options;
            let ctx = ConnectionCtx {
                connection: connection.clone(),
                abs_cwd,
                agent_name,
                agent_version,
                auth_methods,
                capabilities,
                routing: cmd_routing,
                mcp_bridge: cmd_mcp_bridge,
                event_tx: cmd_tx,
                state: Arc::new(Mutex::new(WorkerState {
                    sessions: HashMap::new(),
                    default_session_id: None,
                    list_filter_cwd: false,
                    list_pages: 1,
                    list_request: 0,
                    list_pending: false,
                    list_show_archived: false,
                    last_setup: initial_setup,
                })),
            };

            let (fatal_tx, fatal_rx) = async_channel::bounded::<agent_client_protocol::Error>(1);
            if interactive && ctx.capabilities.can_quota {
                let quota_ctx = ctx.clone();
                let quota_notifications = Arc::clone(&quota_notifications);
                let _ = connection.spawn(async move {
                    // Not asked for by anyone: without an answer there is just no quota.
                    let _ = quota_ctx.query_quota(&quota_notifications).await;
                    Ok(())
                });
            }
            if defer_initial_session {
                let _ = ctx.event_tx.try_send(AgentEvent::Initialized {
                    agent_name: ctx.agent_name.clone(),
                    agent_version: ctx.agent_version.clone(),
                    auth_methods: ctx.auth_methods.clone(),
                    capabilities: ctx.capabilities.clone(),
                });
            } else {
                let init_ctx = ctx.clone();
                let _ = connection.spawn(async move {
                    let setup = init_ctx.lock_state().last_setup.clone();
                    match init_ctx
                        .finish_session_start_ordered(
                            init_ctx
                                .connection
                                .build_session_from(build_new_session_request(
                                    &init_ctx.abs_cwd,
                                    &setup,
                                    &init_ctx.capabilities,
                                    &init_ctx.mcp_bridge,
                                ))
                                .start_session(),
                            |ctx, opened, response| {
                                let config_options =
                                    convert_config_options(response.config_options);
                                let available_commands =
                                    convert_available_commands(response.available_commands);
                                let sid = ctx.register_opened_session(
                                    opened,
                                    config_options.clone(),
                                    available_commands.clone(),
                                );
                                let _ = ctx.event_tx.try_send(AgentEvent::Connected {
                                    agent_name: ctx.agent_name.clone(),
                                    agent_version: ctx.agent_version.clone(),
                                    session_id: sid.clone(),
                                    config_options,
                                    available_commands,
                                    auth_methods: ctx.auth_methods.clone(),
                                    capabilities: ctx.capabilities.clone(),
                                });
                                sid
                            },
                        )
                        .await
                    {
                        Ok(notice_sid) => {
                            notice_local_tools_unreachable(
                                &init_ctx.mcp_bridge,
                                &init_ctx.capabilities,
                                &init_ctx.event_tx,
                                &notice_sid,
                            );
                            init_ctx.refresh_session_list(None).await;
                            if init_ctx.capabilities.can_auth_status
                                && let Ok(resp) = init_ctx
                                    .connection
                                    .send_request(AuthStatusRequest::new())
                                    .block_task()
                                    .await
                            {
                                let _ = init_ctx.event_tx.try_send(AgentEvent::AuthStatusUpdated(
                                    convert_auth_status(resp.state, resp.accounts),
                                ));
                            }
                            if init_ctx.capabilities.can_llm_providers
                                && let Ok(resp) = init_ctx
                                    .connection
                                    .send_request(ListProvidersRequest::new())
                                    .block_task()
                                    .await
                            {
                                let _ = init_ctx.event_tx.try_send(AgentEvent::ProvidersListed(
                                    convert_provider_infos(resp.providers),
                                ));
                            }
                        }
                        Err(err) if err.code == ErrorCode::AuthRequired => {
                            init_ctx.emit_auth_required(Some(err.message));
                        }
                        Err(err) => {
                            let _ = fatal_tx.try_send(err);
                        }
                    }
                    Ok(())
                });
            }

            // 3. Non-blocking UI command dispatcher:
            //    control messages (`RespondPermission`, `RespondElicitation`, `Cancel`,
            //    `CancelSubagent`, `Disconnect`, `Connect`) execute immediately, while every
            //    request-response RPC is spawned onto `connection.spawn(...)` so slow or
            //    re-entrant RPCs (e.g. `auth/login` or `session/new` triggering an elicitation)
            //    never head-of-line block or deadlock the worker.
            let mut fatal_err: Option<agent_client_protocol::Error> = None;
            let exit = loop {
                enum LoopEvent {
                    Request(Result<AgentRequest, async_channel::RecvError>),
                    Terminated,
                    Fatal(agent_client_protocol::Error),
                }

                let next = if let Some(req) = deferred_requests.pop_front() {
                    LoopEvent::Request(Ok(req))
                } else {
                    smol::future::race(
                        smol::future::race(
                            async { LoopEvent::Request(cmd_rx.recv().await) },
                            async {
                                smol::future::race(
                                    async {
                                        connection.terminated().await;
                                    },
                                    async {
                                        connection.incoming_closed().await;
                                    },
                                )
                                .await;
                                LoopEvent::Terminated
                            },
                        ),
                        async {
                            match fatal_rx.recv().await {
                                Ok(err) => LoopEvent::Fatal(err),
                                Err(_) => smol::future::pending().await,
                            }
                        },
                    )
                    .await
                };

                match next {
                    LoopEvent::Fatal(err) => {
                        fatal_err = Some(err);
                        break ConnectionExit::Disconnected;
                    }
                    LoopEvent::Terminated => break ConnectionExit::Disconnected,
                    LoopEvent::Request(Err(_)) => break ConnectionExit::Shutdown,
                    LoopEvent::Request(Ok(req)) => match req {
                        AgentRequest::Connect { target, cwd, setup } => {
                            let handles: Vec<_> = {
                                let mut st = ctx.lock_state();
                                st.default_session_id = None;
                                st.sessions.drain().map(|(_, s)| s.handle).collect()
                            };
                            ctx.lock_routing().clear();
                            close_sessions_bounded(handles).await;
                            break ConnectionExit::Reconnect { target, cwd, setup };
                        }
                        AgentRequest::Disconnect => {
                            let handles: Vec<_> = {
                                let mut st = ctx.lock_state();
                                st.default_session_id = None;
                                st.sessions.drain().map(|(_, s)| s.handle).collect()
                            };
                            ctx.lock_routing().clear();
                            close_sessions_bounded(handles).await;
                            break ConnectionExit::Disconnected;
                        }
                        AgentRequest::Authenticate {
                            method_id,
                            method_name,
                        } => {
                            let _ = ctx
                                .event_tx
                                .try_send(AgentEvent::AuthInProgress { method_name });
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(LoginAuthRequest::new(method_id))
                                    .block_task()
                                    .await
                                {
                                    Ok(_) => {
                                        ensure_session_connected(&task_ctx).await;
                                    }
                                    Err(err) => {
                                        task_ctx.emit_auth_required(Some(format!(
                                            "Authentication failed: {err}"
                                        )));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::RetrySession => {
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                ensure_session_connected(&task_ctx).await;
                                Ok(())
                            });
                        }
                        AgentRequest::Logout => {
                            let handles: Vec<_> = {
                                let mut st = ctx.lock_state();
                                st.default_session_id = None;
                                st.sessions.drain().map(|(_, s)| s.handle).collect()
                            };
                            ctx.lock_routing().clear();
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                close_sessions_bounded(handles).await;
                                match task_ctx
                                    .connection
                                    .send_request(LogoutAuthRequest::new())
                                    .block_task()
                                    .await
                                {
                                    Ok(_) => {
                                        task_ctx.emit_auth_required(Some(
                                            "Signed out. Choose a sign-in method to continue."
                                                .to_string(),
                                        ));
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!("Sign out failed: {err}"),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::Prompt {
                            session_id,
                            content,
                            files,
                            skills,
                        } => {
                            let resolved = {
                                let mut st = ctx.lock_state();
                                let target_sid =
                                    session_id.or_else(|| st.default_session_id.clone());
                                target_sid.map(|id| {
                                    let handle = st.sessions.get(&id).map(|m| m.handle.clone());
                                    if handle.is_some() {
                                        st.default_session_id = Some(id.clone());
                                    }
                                    (id, handle)
                                })
                            };

                            let Some((sid, active)) = resolved else {
                                ctx.emit_auth_required(Some(
                                    "Authentication is required before sending prompts.".to_string(),
                                ));
                                continue;
                            };

                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let blocks = prompt_content_blocks(
                                    &content,
                                    files,
                                    skills,
                                    &task_ctx.capabilities.prompt,
                                )
                                .await;
                                let Some(active) = active else {
                                    reject_for_closed_session(
                                        &task_ctx.event_tx,
                                        &sid,
                                        &blocks,
                                        content,
                                        None,
                                    );
                                    return Ok(());
                                };

                                dispatch_prompt_blocks_with_idempotency(
                                    &task_ctx,
                                    &sid,
                                    &active,
                                    blocks,
                                    content,
                                    None,
                                )
                                .await;
                                Ok(())
                            });
                        }
                        AgentRequest::PromptBlocks {
                            session_id,
                            fallback_content,
                            raw_blocks,
                            idempotency_key,
                        } => {
                            let resolved = {
                                let mut st = ctx.lock_state();
                                let target_sid =
                                    session_id.or_else(|| st.default_session_id.clone());
                                target_sid.map(|id| {
                                    let handle = st.sessions.get(&id).map(|m| m.handle.clone());
                                    if handle.is_some() {
                                        st.default_session_id = Some(id.clone());
                                    }
                                    (id, handle)
                                })
                            };

                            let Some((sid, active)) = resolved else {
                                ctx.emit_auth_required(Some(
                                    "Authentication is required before sending prompts.".to_string(),
                                ));
                                continue;
                            };

                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let mut blocks = blocks_of_json(raw_blocks);
                                if blocks.is_empty() && !fallback_content.is_empty() {
                                    blocks.push(ContentBlock::Text(TextContent::new(
                                        fallback_content.clone(),
                                    )));
                                }
                                if blocks.is_empty() {
                                    // Whoever waits for its turn must know that there is none.
                                    emit_for_session(
                                        &task_ctx.event_tx,
                                        Some(&sid),
                                        AgentEvent::PromptRejected {
                                            error: "There is nothing in this prompt that can be sent."
                                                .to_string(),
                                            idempotency_key: idempotency_key
                                                .unwrap_or_else(generate_idempotency_key),
                                            fallback_content,
                                            raw_blocks: Vec::new(),
                                        },
                                    );
                                    return Ok(());
                                }
                                let Some(active) = active else {
                                    reject_for_closed_session(
                                        &task_ctx.event_tx,
                                        &sid,
                                        &blocks,
                                        fallback_content,
                                        idempotency_key,
                                    );
                                    return Ok(());
                                };

                                dispatch_prompt_blocks_with_idempotency(
                                    &task_ctx,
                                    &sid,
                                    &active,
                                    blocks,
                                    fallback_content,
                                    idempotency_key,
                                )
                                .await;
                                Ok(())
                            });
                        }
                        AgentRequest::Steer {
                            session_id,
                            id,
                            content,
                            files,
                            raw_blocks,
                        } => {
                            let handle = {
                                let st = ctx.lock_state();
                                st.sessions.get(&session_id).map(|m| m.handle.clone())
                            };
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let caps = &task_ctx.capabilities.prompt;
                                let blocks = if raw_blocks.is_empty() {
                                    prompt_content_blocks(&content, files, Vec::new(), caps).await
                                } else {
                                    blocks_of_json(raw_blocks)
                                };
                                let result = match &handle {
                                    Some(active) => steer(&task_ctx, active, blocks).await,
                                    None => Err("This session is not open.".to_string()),
                                };
                                let answered = AgentEvent::SteerAnswered { id, result };
                                let _ = task_ctx.event_tx.try_send(answered);
                                Ok(())
                            });
                        }
                        AgentRequest::Cancel { session_id } => {
                            let resolved = {
                                let st = ctx.lock_state();
                                let target_sid =
                                    session_id.or_else(|| st.default_session_id.clone());
                                target_sid.as_deref().and_then(|id| {
                                    st.sessions.get(id).map(|m| (id.to_string(), m.handle.clone()))
                                })
                            };
                            if let Some((sid, handle)) = resolved
                                && let Err(err) = handle.cancel_active_work()
                            {
                                emit_for_session(
                                    &ctx.event_tx,
                                    Some(&sid),
                                    AgentEvent::Error(format!("Failed to cancel work: {err}")),
                                );
                            }
                        }
                        AgentRequest::CancelSubagent { session_id } => {
                            let notif =
                                CancelSessionNotification::new(SessionId::new(session_id.clone()));
                            if let Err(err) = connection.send_notification(notif) {
                                let _ = ctx.event_tx.try_send(AgentEvent::Error(format!(
                                    "Failed to cancel subagent `{session_id}`: {err}"
                                )));
                            }
                        }
                        AgentRequest::CancelToolCall {
                            session_id,
                            tool_call_id,
                        } => {
                            // Works for both root sessions and nested subagent session IDs.
                            let target_sid = session_id
                                .or_else(|| ctx.lock_state().default_session_id.clone());
                            if let Some(sid) = target_sid.filter(|s| !s.is_empty()) {
                                let task_ctx = ctx.clone();
                                let _ = connection.spawn(async move {
                                    let req = CancelToolCallRequest::new(
                                        SessionId::new(sid.clone()),
                                        tool_call_id.clone(),
                                    );
                                    if let Err(err) =
                                        task_ctx.connection.send_request(req).block_task().await
                                    {
                                        let root_sid = task_ctx
                                            .lock_routing()
                                            .resolve(&sid)
                                            .map(|(root, _)| root);
                                        emit_for_session(
                                            &task_ctx.event_tx,
                                            root_sid.as_deref(),
                                            AgentEvent::Error(format!(
                                                "Failed to cancel tool call `{tool_call_id}`: {err}"
                                            )),
                                        );
                                    }
                                    Ok(())
                                });
                            }
                        }
                        AgentRequest::CancelTerminal {
                            session_id,
                            terminal_id,
                        } => {
                            // Works for both root sessions and nested subagent session IDs.
                            let target_sid = session_id
                                .or_else(|| ctx.lock_state().default_session_id.clone());
                            if let Some(sid) = target_sid.filter(|s| !s.is_empty()) {
                                let task_ctx = ctx.clone();
                                let _ = connection.spawn(async move {
                                    let req = CancelTerminalRequest::new(
                                        SessionId::new(sid.clone()),
                                        TerminalId::new(terminal_id.clone()),
                                    );
                                    if let Err(err) =
                                        task_ctx.connection.send_request(req).block_task().await
                                    {
                                        let root_sid = task_ctx
                                            .lock_routing()
                                            .resolve(&sid)
                                            .map(|(root, _)| root);
                                        emit_for_session(
                                            &task_ctx.event_tx,
                                            root_sid.as_deref(),
                                            AgentEvent::Error(format!(
                                                "Failed to cancel terminal `{terminal_id}`: {err}"
                                            )),
                                        );
                                    }
                                    Ok(())
                                });
                            }
                        }
                        AgentRequest::NewSession {
                            cwd,
                            setup,
                            delegation_id,
                        } => {
                            // A delegated session's setup (workspace MCP stripped) must not
                            // become the default for sessions the worker creates later.
                            if delegation_id.is_none() {
                                ctx.lock_state().last_setup = setup.clone();
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let target_cwd = match cwd {
                                    Some(p) => {
                                        smol::unblock(move || std::fs::canonicalize(&p).unwrap_or(p))
                                            .await
                                    }
                                    None => task_ctx.abs_cwd.clone(),
                                };
                                let created_cwd = target_cwd.clone();
                                // Another agent has named the directory of a delegated session.
                                if delegation_id.is_none() {
                                    let _ = task_ctx
                                        .mcp_bridge
                                        .attach_local_tools([target_cwd.as_path()]);
                                }
                                match task_ctx
                                    .finish_session_start_ordered(
                                        task_ctx
                                            .connection
                                            .build_session_from(build_new_session_request(
                                                &target_cwd,
                                                &setup,
                                                &task_ctx.capabilities,
                                                &task_ctx.mcp_bridge,
                                            ))
                                            .start_session(),
                                        move |ctx, new_session, response| {
                                            let config_options =
                                                convert_config_options(response.config_options);
                                            let available_commands = convert_available_commands(
                                                response.available_commands,
                                            );
                                            let sid = ctx.register_opened_session(
                                                new_session,
                                                config_options.clone(),
                                                available_commands.clone(),
                                            );
                                            let _ =
                                                ctx.event_tx.try_send(AgentEvent::SessionCreated {
                                                    session_id: sid.clone(),
                                                    cwd: Some(created_cwd),
                                                    config_options,
                                                    available_commands,
                                                    delegation_id,
                                                });
                                            sid
                                        },
                                    )
                                    .await
                                {
                                    Ok(_) => {
                                        task_ctx.refresh_session_list(None).await;
                                    }
                                    Err(err) if err.code == ErrorCode::AuthRequired => {
                                        task_ctx.emit_auth_required(Some(err.message));
                                    }
                                    Err(err) => {
                                        let error = format!("Failed to create new session: {err}");
                                        let event = match delegation_id {
                                            Some(delegation_id) => {
                                                AgentEvent::DelegatedSessionFailed {
                                                    delegation_id,
                                                    error,
                                                }
                                            }
                                            None => AgentEvent::Error(error),
                                        };
                                        let _ = task_ctx.event_tx.try_send(event);
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::CloseSession { session_id } => {
                            let removed = {
                                let mut st = ctx.lock_state();
                                let removed = st.sessions.remove(&session_id);
                                if removed.is_some()
                                    && st.default_session_id.as_deref()
                                        == Some(session_id.as_str())
                                {
                                    st.default_session_id = st.sessions.keys().next().cloned();
                                }
                                removed
                            };
                            if let Some(closed) = removed {
                                ctx.lock_routing().remove_root(&session_id);
                                let task_ctx = ctx.clone();
                                let _ = connection.spawn(async move {
                                    let _ = closed.handle.close().block_task().await;
                                    let _ = task_ctx
                                        .event_tx
                                        .try_send(AgentEvent::SessionClosed { session_id });
                                    Ok(())
                                });
                            }
                        }
                        AgentRequest::ListSessions {
                            filter_cwd,
                            cursor,
                            show_archived,
                        } => {
                            {
                                let mut st = ctx.lock_state();
                                st.list_filter_cwd = filter_cwd;
                                st.list_show_archived = show_archived;
                                if cursor.is_none() {
                                    st.list_pages = 1;
                                }
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                task_ctx.refresh_session_list(cursor).await;
                                Ok(())
                            });
                        }
                        AgentRequest::ResumeSession {
                            session_id,
                            cwd: session_cwd,
                            title,
                            cursor,
                            setup,
                        } => {
                            let already_open = {
                                let mut st = ctx.lock_state();
                                st.last_setup = setup.clone();
                                if let Some(existing) = st.sessions.get(&session_id) {
                                    let info = (
                                        existing.config_options.clone(),
                                        existing.available_commands.clone(),
                                    );
                                    st.default_session_id = Some(session_id.clone());
                                    Some(info)
                                } else {
                                    None
                                }
                            };
                            // If this session is already open in memory, reuse its handle immediately
                            // without closing other open sessions or re-replaying history.
                            if let Some((config_options, available_commands)) = already_open {
                                let _ = ctx.event_tx.try_send(AgentEvent::SessionResumed {
                                    session_id,
                                    title,
                                    config_options,
                                    available_commands,
                                });
                                continue;
                            }

                            // Register root routing *before* sending `session/resume` so replayed
                            // `session/update` notifications arriving before `ResumeSessionResponse`
                            // route deterministically into this session's thread.
                            ctx.lock_routing().add_root(&session_id);
                            let _ = ctx.event_tx.try_send(AgentEvent::SessionResuming {
                                session_id: session_id.clone(),
                                title: title.clone(),
                            });

                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let resume_cwd = smol::unblock(move || {
                                    std::fs::canonicalize(&session_cwd).unwrap_or(session_cwd)
                                })
                                .await;
                                let req = build_resume_session_request(
                                    &session_id,
                                    &resume_cwd,
                                    cursor.as_deref(),
                                    &setup,
                                    &task_ctx.capabilities,
                                    &task_ctx.mcp_bridge,
                                );

                                match task_ctx
                                    .connection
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
                                        let config_options =
                                            convert_config_options(response.config_options);
                                        let available_commands =
                                            convert_available_commands(response.available_commands);
                                        let sid = task_ctx.register_opened_session(
                                            resumed,
                                            config_options.clone(),
                                            available_commands.clone(),
                                        );
                                        let _ =
                                            task_ctx.event_tx.try_send(AgentEvent::SessionResumed {
                                                session_id: sid,
                                                title,
                                                config_options,
                                                available_commands,
                                            });
                                    }
                                    Err(err) => {
                                        task_ctx.lock_routing().remove_root(&session_id);
                                        // It is not open here, so the app must not keep it open.
                                        let _ =
                                            task_ctx.event_tx.try_send(AgentEvent::SessionClosed {
                                                session_id: session_id.clone(),
                                            });
                                        if err.code == ErrorCode::AuthRequired {
                                            task_ctx.emit_auth_required(Some(err.message));
                                        } else {
                                            let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                                format!(
                                                    "Failed to resume session `{session_id}`: {err}"
                                                ),
                                            ));
                                        }
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::ForkSession { session_id, cwd, cursor_id, setup } => {
                            ctx.fork_session(session_id, cwd, cursor_id, setup, None);
                        }
                        AgentRequest::DelegatedFork { session_id, cwd, cursor_id, setup, delegation_id } => {
                            ctx.fork_session(session_id, Some(cwd), cursor_id, setup, Some(delegation_id));
                        }
                        AgentRequest::RewindSession {
                            session_id,
                            cursor_id,
                        } => {
                            let active = ctx
                                .lock_state()
                                .sessions
                                .get(&session_id)
                                .map(|m| m.handle.clone());
                            let Some(active) = active else {
                                emit_for_session(
                                    &ctx.event_tx,
                                    Some(&session_id),
                                    AgentEvent::Error(format!(
                                        "Cannot rewind session `{session_id}`: session is not open."
                                    )),
                                );
                                continue;
                            };
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match active
                                    .rewind(CursorId::new(cursor_id.clone()))
                                    .block_task()
                                    .await
                                {
                                    Ok(_) => {}
                                    Err(err) if err.code == ErrorCode::AuthRequired => {
                                        task_ctx.emit_auth_required(Some(err.message));
                                    }
                                    Err(err) => {
                                        emit_for_session(
                                            &task_ctx.event_tx,
                                            Some(&session_id),
                                            AgentEvent::Error(format!(
                                                "Failed to rewind session to `{cursor_id}`: {err}"
                                            )),
                                        );
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::SetSessionTitle { session_id, title } => {
                            if !ctx.capabilities.can_set_title {
                                let _ = ctx.event_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.title support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(SetSessionTitleRequest::new(
                                        session_id.clone(),
                                        title,
                                    ))
                                    .block_task()
                                    .await
                                {
                                    Ok(resp) => {
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::SessionInfoUpdated {
                                                session_id,
                                                title: FieldPatch::Set(resp.title),
                                                updated_at: FieldPatch::Unchanged,
                                            },
                                        );
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!(
                                                "Failed to rename session `{session_id}`: {err}"
                                            ),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::ArchiveSession { session_id } => {
                            if !ctx.capabilities.can_archive_session {
                                let _ = ctx.event_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.archive support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(ArchiveSessionRequest::new(session_id.clone()))
                                    .block_task()
                                    .await
                                {
                                    Ok(_) => {
                                        {
                                            let mut st = task_ctx.lock_state();
                                            st.sessions.remove(&session_id);
                                            if st.default_session_id.as_deref()
                                                == Some(session_id.as_str())
                                            {
                                                st.default_session_id =
                                                    st.sessions.keys().next().cloned();
                                            }
                                        }
                                        task_ctx.lock_routing().remove_root(&session_id);
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::SessionArchived {
                                                session_id: session_id.clone(),
                                                archived: true,
                                            },
                                        );
                                        task_ctx.ensure_replacement_session_if_empty().await;
                                        task_ctx.refresh_session_list(None).await;
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!(
                                                "Failed to archive session `{session_id}`: {err}"
                                            ),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::UnarchiveSession { session_id } => {
                            if !ctx.capabilities.can_archive_session {
                                let _ = ctx.event_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.archive support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(UnarchiveSessionRequest::new(session_id.clone()))
                                    .block_task()
                                    .await
                                {
                                    Ok(_) => {
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::SessionArchived {
                                                session_id,
                                                archived: false,
                                            },
                                        );
                                        task_ctx.refresh_session_list(None).await;
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!(
                                                "Failed to unarchive session `{session_id}`: {err}"
                                            ),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::DeleteSession { session_id } => {
                            if !ctx.capabilities.can_delete_session {
                                let _ = ctx.event_tx.try_send(AgentEvent::Error(
                                    "This ACP v2 agent does not advertise session.delete support."
                                        .to_string(),
                                ));
                                continue;
                            }
                            let removed = {
                                let mut st = ctx.lock_state();
                                let removed = st.sessions.remove(&session_id);
                                if removed.is_some()
                                    && st.default_session_id.as_deref()
                                        == Some(session_id.as_str())
                                {
                                    st.default_session_id = st.sessions.keys().next().cloned();
                                }
                                removed
                            };
                            if removed.is_some() {
                                ctx.lock_routing().remove_root(&session_id);
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let was_open = removed.is_some();
                                if let Some(closed) = removed {
                                    let _ = closed.handle.close().block_task().await;
                                }
                                match task_ctx
                                    .connection
                                    .send_request(DeleteSessionRequest::new(session_id.clone()))
                                    .block_task()
                                    .await
                                {
                                    Ok(_) => {
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::SessionDeleted {
                                                session_id: session_id.clone(),
                                            },
                                        );
                                        if interactive {
                                            task_ctx.ensure_replacement_session_if_empty().await;
                                        }
                                        task_ctx.refresh_session_list(None).await;
                                    }
                                    Err(err) => {
                                        if was_open {
                                            let _ = task_ctx.event_tx.try_send(
                                                AgentEvent::SessionClosed {
                                                    session_id: session_id.clone(),
                                                },
                                            );
                                        }
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!(
                                                "Failed to delete session `{session_id}`: {err}"
                                            ),
                                        ));
                                        if interactive {
                                            task_ctx.ensure_replacement_session_if_empty().await;
                                        }
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::SetConfigOption {
                            session_id,
                            config_id,
                            value,
                        } => {
                            let resolved = {
                                let st = ctx.lock_state();
                                let target_sid =
                                    session_id.or_else(|| st.default_session_id.clone());
                                target_sid.as_deref().and_then(|id| {
                                    st.sessions.get(id).map(|m| (id.to_string(), m.handle.clone()))
                                })
                            };
                            if let Some((sid, handle)) = resolved {
                                let task_ctx = ctx.clone();
                                let _ = connection.spawn(async move {
                                    let wire_val = match value {
                                        ConfigOptionValueUi::Id(id) => {
                                            SessionConfigOptionValue::id(id)
                                        }
                                        ConfigOptionValueUi::Boolean(b) => {
                                            SessionConfigOptionValue::Boolean { value: b }
                                        }
                                    };
                                    match handle
                                        .set_config_option(config_id, wire_val)
                                        .block_task()
                                        .await
                                    {
                                        Ok(resp) => {
                                            let updated =
                                                convert_config_options(resp.config_options);
                                            if let Some(managed) =
                                                task_ctx.lock_state().sessions.get_mut(&sid)
                                            {
                                                managed.config_options = updated.clone();
                                            }
                                            emit_for_session(
                                                &task_ctx.event_tx,
                                                Some(&sid),
                                                AgentEvent::ConfigOptionsUpdated(updated),
                                            );
                                        }
                                        Err(err) => {
                                            emit_for_session(
                                                &task_ctx.event_tx,
                                                Some(&sid),
                                                AgentEvent::Error(format!(
                                                    "Failed to update session option: {err}"
                                                )),
                                            );
                                        }
                                    }
                                    Ok(())
                                });
                            }
                        }
                        AgentRequest::QueryAuthStatus => {
                            if !ctx.capabilities.can_auth_status {
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(AuthStatusRequest::new())
                                    .block_task()
                                    .await
                                {
                                    Ok(resp) => {
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::AuthStatusUpdated(convert_auth_status(
                                                resp.state,
                                                resp.accounts,
                                            )),
                                        );
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!("Failed to query auth status: {err}"),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::QueryQuota { reply } => {
                            if !ctx.capabilities.can_quota {
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let quota_notifications = Arc::clone(&quota_notifications);
                            let _ = connection.spawn(async move {
                                let quota = task_ctx.query_quota(&quota_notifications).await;
                                let _ = reply.try_send(quota.map_err(|err| err.to_string()));
                                Ok(())
                            });
                        }
                        AgentRequest::QuerySessionStatus { session_id } => {
                            if !ctx.capabilities.can_session_status {
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(SessionStatusRequest::new(session_id.clone()))
                                    .block_task()
                                    .await
                                {
                                    Ok(resp) => {
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::SessionStatusReported {
                                                session_id,
                                                status: convert_session_status(resp.status),
                                            },
                                        );
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!(
                                                "Failed to query status for `{session_id}`: {err}"
                                            ),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::QuerySessionOptions {
                            cwd,
                            additional_directories,
                            session_id,
                        } => {
                            if !ctx.capabilities.can_session_options {
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let abs_cwd = smol::unblock(move || {
                                    std::fs::canonicalize(&cwd).unwrap_or(cwd)
                                })
                                .await;
                                let mut req = SessionOptionsRequest::new(AbsolutePath::new(abs_cwd));
                                if !additional_directories.is_empty() {
                                    let abs_dirs = smol::unblock(move || {
                                        additional_directories
                                            .into_iter()
                                            .map(|d| {
                                                AbsolutePath::new(
                                                    std::fs::canonicalize(&d).unwrap_or(d),
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                    .await;
                                    req = req.additional_directories(abs_dirs);
                                }
                                if let Some(ref sid) = session_id {
                                    req = req.session_id(SessionId::new(sid.clone()));
                                }
                                match task_ctx
                                    .connection
                                    .send_request(req)
                                    .block_task()
                                    .await
                                {
                                    Ok(resp) => {
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::SessionOptionsLoaded {
                                                session_id,
                                                config_options: convert_config_options(
                                                    resp.config_options,
                                                ),
                                                available_commands: convert_available_commands(
                                                    resp.available_commands,
                                                ),
                                            },
                                        );
                                    }
                                    Err(err) if err.code == ErrorCode::AuthRequired => {
                                        task_ctx.emit_auth_required(Some(err.message));
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!("Failed to query session options: {err}"),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::ListProviders => {
                            if !ctx.capabilities.can_llm_providers {
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(ListProvidersRequest::new())
                                    .block_task()
                                    .await
                                {
                                    Ok(resp) => {
                                        let _ = task_ctx.event_tx.try_send(
                                            AgentEvent::ProvidersListed(convert_provider_infos(
                                                resp.providers,
                                            )),
                                        );
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!("Failed to list LLM providers: {err}"),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::SetProvider {
                            provider_id,
                            api_type,
                            base_url,
                            headers,
                        } => {
                            if !ctx.capabilities.can_llm_providers {
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                let mut req = SetProviderRequest::new(
                                    provider_id.clone(),
                                    llm_protocol_to_wire(api_type),
                                    base_url,
                                );
                                req.headers.extend(headers);
                                match task_ctx.connection.send_request(req).block_task().await {
                                    Ok(_) => {
                                        if let Ok(resp) = task_ctx
                                            .connection
                                            .send_request(ListProvidersRequest::new())
                                            .block_task()
                                            .await
                                        {
                                            let _ = task_ctx.event_tx.try_send(
                                                AgentEvent::ProvidersListed(
                                                    convert_provider_infos(resp.providers),
                                                ),
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!(
                                                "Failed to configure provider `{provider_id}`: {err}"
                                            ),
                                        ));
                                    }
                                }
                                Ok(())
                            });
                        }
                        AgentRequest::DisableProvider { provider_id } => {
                            if !ctx.capabilities.can_llm_providers {
                                continue;
                            }
                            let task_ctx = ctx.clone();
                            let _ = connection.spawn(async move {
                                match task_ctx
                                    .connection
                                    .send_request(DisableProviderRequest::new(provider_id.clone()))
                                    .block_task()
                                    .await
                                {
                                    Ok(_) => {
                                        if let Ok(resp) = task_ctx
                                            .connection
                                            .send_request(ListProvidersRequest::new())
                                            .block_task()
                                            .await
                                        {
                                            let _ = task_ctx.event_tx.try_send(
                                                AgentEvent::ProvidersListed(
                                                    convert_provider_infos(resp.providers),
                                                ),
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        let _ = task_ctx.event_tx.try_send(AgentEvent::Error(
                                            format!(
                                                "Failed to disable provider `{provider_id}`: {err}"
                                            ),
                                        ));
                                    }
                                }
                                Ok(())
                            });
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
                        AgentRequest::CannotAnswer { request_id } => {
                            // Without its sender, whoever waits gives up.
                            if let Ok(mut guard) = cmd_perm_map.lock() {
                                guard.remove(&request_id);
                            }
                            if let Ok(mut guard) = cmd_elicit_map.lock() {
                                guard.remove(&request_id);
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

            if let Some(err) = fatal_err {
                return Err(err);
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

async fn ensure_session_connected(ctx: &ConnectionCtx) {
    let existing = {
        let st = ctx.lock_state();
        st.default_session_id
            .as_deref()
            .and_then(|id| {
                st.sessions.get(id).map(|m| {
                    (
                        id.to_string(),
                        m.config_options.clone(),
                        m.available_commands.clone(),
                    )
                })
            })
            .or_else(|| {
                st.sessions.iter().next().map(|(id, m)| {
                    (
                        id.clone(),
                        m.config_options.clone(),
                        m.available_commands.clone(),
                    )
                })
            })
    };
    if let Some((sid, config_options, available_commands)) = existing {
        let notice_sid = sid.clone();
        let _ = ctx.event_tx.try_send(AgentEvent::Connected {
            agent_name: ctx.agent_name.clone(),
            agent_version: ctx.agent_version.clone(),
            session_id: sid,
            config_options,
            available_commands,
            auth_methods: ctx.auth_methods.clone(),
            capabilities: ctx.capabilities.clone(),
        });
        notice_local_tools_unreachable(
            &ctx.mcp_bridge,
            &ctx.capabilities,
            &ctx.event_tx,
            &notice_sid,
        );
        ctx.refresh_session_list(None).await;
        return;
    }

    let setup = ctx.lock_state().last_setup.clone();
    match ctx
        .finish_session_start_ordered(
            ctx.connection
                .build_session_from(build_new_session_request(
                    &ctx.abs_cwd,
                    &setup,
                    &ctx.capabilities,
                    &ctx.mcp_bridge,
                ))
                .start_session(),
            |ctx, opened, response| {
                let config_options = convert_config_options(response.config_options);
                let available_commands = convert_available_commands(response.available_commands);
                let sid = ctx.register_opened_session(
                    opened,
                    config_options.clone(),
                    available_commands.clone(),
                );
                let _ = ctx.event_tx.try_send(AgentEvent::Connected {
                    agent_name: ctx.agent_name.clone(),
                    agent_version: ctx.agent_version.clone(),
                    session_id: sid.clone(),
                    config_options,
                    available_commands,
                    auth_methods: ctx.auth_methods.clone(),
                    capabilities: ctx.capabilities.clone(),
                });
                sid
            },
        )
        .await
    {
        Ok(notice_sid) => {
            notice_local_tools_unreachable(
                &ctx.mcp_bridge,
                &ctx.capabilities,
                &ctx.event_tx,
                &notice_sid,
            );
            ctx.refresh_session_list(None).await;
        }
        Err(err) if err.code == ErrorCode::AuthRequired => {
            ctx.emit_auth_required(Some(err.message));
        }
        Err(err) => {
            ctx.emit_auth_required(Some(format!("Failed to start session: {err}")));
        }
    }
}

/// Load up to `pages` pages of the session list from `cursor` on; returns their sessions and the
/// cursor of the next page.
async fn fetch_session_list(
    connection: &ConnectionTo<Agent>,
    filter_cwd: Option<&Path>,
    mut cursor: Option<String>,
    pages: usize,
    show_archived: bool,
) -> Option<(Vec<SessionSummary>, Option<String>)> {
    let mut sessions: Vec<SessionSummary> = Vec::new();
    let mut seen = HashSet::new();
    for page in 0..pages {
        let mut req = ListSessionsRequest::new();
        if let Some(dir) = filter_cwd {
            req = req.cwd(AbsolutePath::new(dir));
        }
        if let Some(tok) = cursor.clone() {
            req = req.cursor(SessionListCursor::new(tok));
        }
        if show_archived {
            req = req.archived(SessionArchiveFilter::Include);
        }

        match connection.send_request(req).block_task().await {
            Ok(resp) => {
                for session in resp.sessions.into_iter().map(convert_session_info) {
                    // A session that was used in the meantime can be on two pages.
                    if seen.insert(session.session_id.clone()) {
                        sessions.push(session);
                    }
                }
                cursor = resp.next_cursor.map(|c| c.0.to_string());
                if cursor.is_none() {
                    break;
                }
            }
            Err(err) => {
                // Some agents may not persist sessions or may return method-not-found;
                // log cleanly and keep the UI functional rather than interrupting the chat.
                tracing::debug!("ACP v2 session/list unavailable or failed: {err}");
                if page == 0 {
                    return None;
                }
                break;
            }
        }
    }
    Some((sessions, cursor))
}
