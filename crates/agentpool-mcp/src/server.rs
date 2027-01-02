//! The MCP server and tasks of one client.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use agentpool_service::scripts::{self, RUN_SCRIPT, RunScript, Script};
use agentpool_service::{
    ASK_AGENT, Agents, Ask, Asker, Caller, Question, User, answer_result, arguments, mask, saved,
    tools, waits,
};
use anyhow::Result;
use rmcp::model::*;
use rmcp::service::{NotificationContext, Peer, RequestContext, RoleServer};
use rmcp::task_manager::{TaskContext, TaskExit, TaskManager, TaskOptions};
use rmcp::{ErrorData, ServerHandler};
use serde_json::{Value, json};

/// A result stays readable for a day after the call, and so does a question.
const TASK_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const TASK_POLL_MS: u64 = 1000;
/// A script may wait for longer. That is the most that 31 bits of milliseconds can hold, which is
/// what timers of clients can be.
const SCRIPT_TTL_MS: u64 = 24 * TASK_TTL_MS;
/// On this machine, so it is there at once or not at all.
const INBOX_LIMIT: Duration = Duration::from_secs(5);

const INSTRUCTIONS: &str = "Ask other coding agents (other models, other vendors) for a review, \
    a second opinion or a piece of work. `agent_info` tells which there are, with their models, \
    modes and remaining quota; `ask_agent` gives one a prompt. Both take a `pick` instead of a \
    name: the best model by a score, with limits such as the quota left, or several of them with a \
    `count`. The agent sees only that prompt and the folder, nothing of this conversation. Each \
    answer names its session: pass it back to follow up in the same context. `past_sessions` searches \
    and queries all conversations that agents have had on this computer. With `set_hook` you can \
    react to all that goes on between client and agents, e.g. refuse a permission or run a command \
    when a turn ends. `run_script` runs a program that prompts agents, waits and decides without \
    you. What one of yours says while it runs can come as a message that begins with its ID: news \
    to act on or to note. Nobody is there to read an answer.";

/// The client's user, and what they can be asked.
struct Client {
    way: Way,
    /// `None` if the client can't ask anything.
    can: Option<ElicitationCapability>,
    /// Questions so far.
    asked: AtomicU64,
    /// For what a script says that it has started.
    inbox: Option<PathBuf>,
    /// It didn't take a message, so nobody waits for it again.
    is_deaf: AtomicBool,
}

/// How a question gets to the user, depending on how the tool runs.
enum Way {
    /// In a background task: the question becomes the task's state.
    Task(TaskContext),
    /// During a normal call: a request to the client (which MCP 2026-07-28 has no more).
    Call(Peer<RoleServer>),
}

impl Client {
    fn new(can: Option<ElicitationCapability>, way: Way) -> Self {
        let asked = AtomicU64::new(0);
        Self {
            way,
            can,
            asked,
            inbox: None,
            is_deaf: AtomicBool::new(false),
        }
    }

    fn with_inbox(mut self, inbox: Option<PathBuf>) -> Self {
        self.inbox = inbox;
        self
    }

    fn in_call(context: &RequestContext<RoleServer>) -> Self {
        let capabilities = context.client_capabilities().unwrap_or_default();
        Self::new(capabilities.elicitation, Way::Call(context.peer.clone()))
    }

    /// If the client supports tasks.
    fn in_task(
        context: &RequestContext<RoleServer>,
    ) -> Option<impl FnOnce(&TaskContext) -> Self + use<>> {
        let capabilities = context.client_capabilities().unwrap_or_default();
        let has_tasks = capabilities.supports_tasks();
        has_tasks.then_some(move |task: &TaskContext| {
            Self::new(capabilities.elicitation, Way::Task(task.clone()))
        })
    }
}

impl User for Client {
    async fn ask(&self, asker: &Asker, question: &Question) -> Option<Value> {
        let can = self.can.as_ref()?;
        let can_answer = if question.is_link() {
            can.supports_url()
        } else {
            can.supports_form()
        };
        if !can_answer {
            return None;
        }
        let mut params = question.params(asker.name());
        let message = question.message(asker.name());
        params["message"] = json!(format!("{message}\n\n{}", asker.works()));
        mask::value(&mut params);
        match &self.way {
            Way::Task(task) => {
                let request = json!({ "method": "elicitation/create", "params": params });
                let request: InputRequest = serde_json::from_value(request).ok()?;
                // The question's own ID is only one for its agent.
                let number = self.asked.fetch_add(1, Ordering::Relaxed) + 1;
                let key = format!("question-{number}");
                task.request_input(key, request).await.ok()
            }
            Way::Call(peer) => {
                let params: ElicitRequestParams = serde_json::from_value(params).ok()?;
                let result = peer.create_elicitation(params).await.ok()?;
                serde_json::to_value(result).ok()
            }
        }
    }

    async fn say(&self, script: &str, text: &str) {
        if let Some(inbox) = &self.inbox
            && !self.is_deaf.load(Ordering::Relaxed)
        {
            let text = format!("{script} says, and goes on:\n{text}");
            // If that fails: the result has it, too.
            let posted = tokio::time::timeout(INBOX_LIMIT, post(inbox, &text)).await;
            self.is_deaf
                .store(!matches!(posted, Ok(Ok(()))), Ordering::Relaxed);
        }
    }

    fn progress(&self, message: &str) {
        if let Way::Task(task) = &self.way {
            let mut message = message.to_owned();
            mask::text(&mut message);
            task.set_status_message(message);
        }
    }
}

/// Bring Claude Code a message: between two steps if it works, else as a new turn. Without the
/// session's token, so its settings for messages from outside decide.
#[cfg(unix)]
async fn post(inbox: &Path, text: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let message = json!({ "type": "user", "message": { "role": "user", "content": text } });
    let mut inbox = tokio::net::UnixStream::connect(inbox).await?;
    inbox.write_all(format!("{message}\n").as_bytes()).await?;
    inbox.shutdown().await
}

/// A named pipe there, which wants the token.
#[cfg(not(unix))]
async fn post(_inbox: &Path, _text: &str) -> std::io::Result<()> {
    Ok(())
}

fn text_result(result: Result<String>) -> CallToolResult {
    mask::result(match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(error) => CallToolResult::error(vec![ContentBlock::text(format!("{error:#}"))]),
    })
}

/// The server of one client. The agents can be there for others too.
#[derive(Clone)]
pub struct Server {
    agents: Arc<Agents>,
    tasks: TaskManager,
    cwd: Option<PathBuf>,
    /// Of the Claude Code session that has started the client's process.
    inbox: Option<PathBuf>,
    /// Shared-server client PID for lazy ancestry lookup; `None` in standalone mode (not nested).
    client_pid: Option<Option<u32>>,
    /// Cached result of checking whether `client_pid` descends from this server.
    nested: Arc<tokio::sync::OnceCell<bool>>,
    /// The scripts that calls without a task wait for, which they have started.
    waiting: Arc<std::sync::Mutex<HashMap<RequestId, Arc<Script>>>>,
}

impl Server {
    pub fn new(
        agents: Arc<Agents>,
        cwd: Option<PathBuf>,
        inbox: Option<PathBuf>,
        client_pid: Option<Option<u32>>,
    ) -> Self {
        Self {
            agents,
            tasks: TaskManager::new(),
            cwd,
            inbox,
            client_pid,
            nested: Arc::new(tokio::sync::OnceCell::new()),
            waiting: Arc::default(),
        }
    }

    /// Look up the client's process ancestry at most once, only when it first asks an agent or
    /// starts a new script (never for `running_prompts`, `agent_info`, etc.).
    async fn is_nested(&self) -> bool {
        let Some(pid) = self.client_pid else {
            return false;
        };
        *self
            .nested
            .get_or_init(|| async move {
                tokio::task::spawn_blocking(move || agentpool_service::machine::nested_client(pid))
                    .await
                    .unwrap_or(true)
            })
            .await
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<RequestId, Arc<Script>>> {
        self.waiting.lock().expect("waiting calls")
    }

    /// The client is gone: cancel its turns. Its scripts go on.
    pub fn leave(&self) {
        self.tasks.shutdown();
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_tasks()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(
                "agentpool-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let store = self.agents.store();
        let all: Vec<String> = store.profiles().iter().map(|p| p.id.clone()).collect();
        let on: Vec<String> = store.enabled().map(|p| p.id.clone()).collect();
        let tools = tools(&all, &on);
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match request.name.as_ref() {
            ASK_AGENT => {
                let programs = match saved::prompts(self.agents.script_folder()).await {
                    Ok(programs) => programs,
                    Err(error) => return Ok(text_result(Err(error)).into()),
                };
                let args = Value::Object(request.arguments.unwrap_or_default());
                let ask = Ask::new(args, None, programs)
                    .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
                if let Ask::Ready(request) = &ask
                    && let Some(agent) = request.agent()
                    && let Err(error) = self.agents.find(agent)
                {
                    return Ok(text_result(Err(error)).into());
                }
                let name = context.client_info().map(|client| client.name);
                let nested = self.is_nested().await;
                let Some(client) = Client::in_task(&context) else {
                    let caller = Caller::new(name, None).with_nested(nested);
                    let client = Client::in_call(&context);
                    return tokio::select! {
                        biased;
                        () = context.ct.cancelled() => {
                            Err(ErrorData::internal_error("cancelled", None))
                        }
                        answer = self.agents.ask(ask, caller, &client) => {
                            Ok(mask::result(answer_result(answer)).into())
                        }
                    };
                };
                let agents = Arc::clone(&self.agents);
                let mut options = TaskOptions::new().with_ttl_ms(TASK_TTL_MS);
                options.poll_interval_ms = Some(TASK_POLL_MS);
                let task = self.tasks.spawn(options, move |task| {
                    Box::pin(async move {
                        let client = client(&task);
                        let caller =
                            Caller::new(name, Some(task.task_id().to_owned())).with_nested(nested);
                        // Cancelling also ends the open question, which is no answer to it.
                        tokio::select! {
                            biased;
                            () = task.cancelled() => Err(TaskExit::Cancelled),
                            answer = agents.ask(ask, caller, &client) => Ok(mask::result(answer_result(answer))),
                        }
                    })
                });
                Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
            }
            waits::NAME => {
                let client = context.client_info().map(|client| client.name);
                let wait = self.agents.open_wait(
                    arguments(request.arguments)?,
                    client.as_deref(),
                    self.cwd.as_deref(),
                );
                let wait = match wait {
                    Ok(wait) => wait,
                    Err(error) => return Ok(text_result(Err(error)).into()),
                };
                if Client::in_task(&context).is_none() {
                    return tokio::select! {
                        () = context.ct.cancelled() => Err(ErrorData::internal_error("cancelled", None)),
                        answer = wait.in_call(waits::CALL_LIMIT) => Ok(text_result(answer).into()),
                    };
                }
                let mut options = TaskOptions::new()
                    .with_ttl_ms(SCRIPT_TTL_MS)
                    .with_status_message(wait.id());
                options.poll_interval_ms = Some(TASK_POLL_MS);
                let task = self.tasks.spawn(options, move |task| {
                    Box::pin(async move {
                        tokio::select! {
                            biased;
                            // Only cancel_prompt stops the server wait. Any call may detach.
                            () = task.cancelled() => Err(TaskExit::Cancelled),
                            answer = wait.result() => Ok(text_result(answer)),
                        }
                    })
                });
                Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
            }
            RUN_SCRIPT => {
                let request: RunScript = arguments(request.arguments)?;
                let name = context.client_info().map(|client| client.name);
                let nested = if request.is_new() {
                    self.is_nested().await
                } else {
                    false
                };
                let opened =
                    scripts::open(&self.agents, request, name, self.cwd.clone(), None, nested)
                        .await;
                let (script, is_new) = match opened {
                    Ok(opened) => opened,
                    Err(error) => return Ok(text_result(Err(error)).into()),
                };
                // Who only waits for it gets all of that with the result.
                // An agent that Claude has started in its shell has Claude's inbox in its environment.
                let is_claude = context
                    .client_info()
                    .is_some_and(|client| client.name == "claude-code");
                let inbox = self.inbox.clone().filter(|_| is_new && is_claude);
                let Some(client) = Client::in_task(&context) else {
                    if is_new {
                        self.waiting()
                            .insert(context.id.clone(), Arc::clone(&script));
                    }
                    let client = Client::in_call(&context).with_inbox(inbox);
                    return tokio::select! {
                        biased;
                        // Also if the client is gone: only `on_cancelled` ends the script.
                        () = context.ct.cancelled() => {
                            Err(ErrorData::internal_error("cancelled", None))
                        }
                        () = script.follow(&client) => {
                            self.waiting().remove(&context.id);
                            Ok(mask::result(script.report()).into())
                        }
                    };
                };
                let mut options = TaskOptions::new()
                    .with_ttl_ms(SCRIPT_TTL_MS)
                    .with_status_message(script.id());
                options.poll_interval_ms = Some(TASK_POLL_MS);
                let started = is_new.then(|| Arc::clone(&script));
                let task = self.tasks.spawn(options, move |task| {
                    Box::pin(async move {
                        let client = client(&task).with_inbox(inbox);
                        tokio::select! {
                            biased;
                            () = task.cancelled() => {
                                // Not if the client is gone.
                                if is_new && task.is_cancel_requested() {
                                    script.cancel();
                                }
                                Err(TaskExit::Cancelled)
                            }
                            () = script.follow(&client) => Ok(mask::result(script.report())),
                        }
                    })
                });
                if let Some(script) = started {
                    script.set_task(task.task_id.clone());
                }
                Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
            }
            name => {
                let client = context.client_info().map(|client| client.name);
                let result = self.agents.invoke(
                    name,
                    request.arguments,
                    self.cwd.as_deref(),
                    client.as_deref(),
                );
                tokio::select! {
                    biased;
                    () = context.ct.cancelled() => Err(ErrorData::internal_error("cancelled", None)),
                    result = result => Ok(text_result(result?).into()),
                }
            }
        }
    }

    async fn on_cancelled(
        &self,
        notification: CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        let script = notification.request_id;
        let script = script.and_then(|id| self.waiting().remove(&id));
        if let Some(script) = script {
            script.cancel();
        }
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, ErrorData> {
        Ok(GetTaskResult::new(self.tasks.get_task(&request.task_id)?))
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.tasks
            .update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.agents.cancel_task(&request.task_id);
        self.tasks.cancel_task(&request.task_id)
    }
}
