//! Answers as data: the agent hands its answer in with an MCP tool that takes what the caller wants.
//!
//! Every agent takes MCP servers that it starts itself, so it gets `agentpool-mcp answer`. That only
//! passes on what comes, over a connection to 127.0.0.1 which starts with a token of its own, and the
//! tool is served here, where the call waits for the answer.

use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use agentpool_core::services::agent::{McpServerConfig, ToolCallBlock};
use agentpool_core::services::workspace_mcp::random_token;
use agentpool_core::thread::ToolCallEntry;
use anyhow::{Context as _, Result, anyhow, bail};
use jsonschema::Validator;
use rmcp::model::*;
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceExt as _};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OnceCell;

/// No other server of an agent should have this name.
const SERVER: &str = "agentpool-answer";
const TOOL: &str = "answer";
/// Where the server that the agent starts gets the port and the token from.
const PLACE: &str = "AGENTPOOL_ANSWER";
/// For the token.
const HELLO_LIMIT: Duration = Duration::from_secs(5);
/// The agent is told so many mistakes at once, and so much of each.
const MAX_PROBLEMS: usize = 10;
const MAX_PROBLEM: usize = 300;

/// What the agent is told besides the prompt.
pub(crate) const REQUEST: &str =
    "Give your answer with the tool `answer` of the MCP server `agentpool-answer`.";
/// If it has not done that.
pub(crate) const REMINDER: &str = "There is no answer yet: give it with the tool `answer` of the MCP server \
    `agentpool-answer`.";

/// What the caller wants.
pub(crate) struct Schema {
    schema: Value,
    validator: Validator,
    /// The schema as an object, which the input of a tool has to be.
    input: Arc<JsonObject>,
    /// The answer is in the field [`TOOL`] of the input.
    is_wrapped: bool,
}

impl Schema {
    pub fn new(schema: Map<String, Value>) -> Result<Self> {
        // Some models take none of these at the top.
        let is_object = schema.get("type").is_some_and(|kind| kind == "object")
            && !["anyOf", "oneOf", "allOf"]
                .iter()
                .any(|key| schema.contains_key(*key));
        let input = if is_object {
            schema.clone()
        } else {
            wrapped(schema.clone())
        };
        let schema = Value::Object(schema);
        let validator = jsonschema::validator_for(&schema)
            .map_err(|error| anyhow!("The `schema` is not valid: {}", cut(&error.to_string())))?;
        Ok(Self {
            schema,
            validator,
            input: Arc::new(input),
            is_wrapped: !is_object,
        })
    }

    /// The answer in a call of the tool, or what is wrong with it.
    fn check(&self, mut input: JsonObject) -> Result<Value, String> {
        let answer = if self.is_wrapped {
            let answer = input.remove(TOOL);
            answer.ok_or_else(|| format!("- the field `{TOOL}` is missing"))?
        } else {
            Value::Object(input)
        };
        let problems = self.validator.iter_errors(&answer).take(MAX_PROBLEMS);
        let problems: Vec<String> = problems
            .map(|problem| {
                let place = problem.instance_path().to_string();
                let place = if place.is_empty() { "/" } else { &place };
                format!("- {place}: {}", cut(&problem.to_string()))
            })
            .collect();
        if problems.is_empty() {
            Ok(answer)
        } else {
            Err(problems.join("\n"))
        }
    }
}

fn cut(text: &str) -> String {
    let mut short: String = text.chars().take(MAX_PROBLEM).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

/// An object with `schema` as its one field. The definitions stay at the top, where references look
/// for them.
fn wrapped(mut schema: Map<String, Value>) -> JsonObject {
    let mut object = Map::new();
    for key in ["$schema", "$id", "$defs", "definitions"] {
        if let Some(value) = schema.remove(key) {
            object.insert(key.into(), value);
        }
    }
    let mut schema = Value::Object(schema);
    move_references(&mut schema);
    object.values_mut().for_each(move_references);
    object.insert("type".into(), json!("object"));
    object.insert("properties".into(), json!({ TOOL: schema }));
    object.insert("required".into(), json!([TOOL]));
    object.insert("additionalProperties".into(), json!(false));
    object
}

fn move_references(schema: &mut Value) {
    match schema {
        Value::Array(items) => items.iter_mut().for_each(move_references),
        Value::Object(fields) => {
            for (key, value) in fields {
                match value {
                    Value::String(target) if key == "$ref" => {
                        let stays = ["#/$defs/", "#/definitions/"]
                            .iter()
                            .any(|start| target.starts_with(start));
                        if let Some(path) = target.strip_prefix('#')
                            && (path.is_empty() || path.starts_with('/'))
                            && !stays
                        {
                            *target = format!("#/properties/{TOOL}{path}");
                        }
                    }
                    value => move_references(value),
                }
            }
        }
        _ => {}
    }
}

/// The tool for the answers of one session.
pub(crate) struct AnswerTool {
    schema: Arc<Schema>,
    program: PathBuf,
    port: u16,
    token: String,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// A prompt waits for an answer.
    is_open: bool,
    answer: Option<Value>,
    /// What was wrong with the last one that did not match.
    problem: Option<String>,
}

impl AnswerTool {
    /// Whether a prompt waits for an answer.
    pub fn is_open(&self) -> bool {
        self.lock().is_open
    }

    pub fn has_schema_of(&self, other: &Self) -> bool {
        self.schema.schema == other.schema.schema
    }

    /// The server to open a session with: started by the agent, or here and offered `over_acp`.
    pub fn server(&self, over_acp: bool) -> McpServerConfig {
        let name = SERVER.to_owned();
        let command = self.program.clone();
        let args = vec!["answer".to_owned()];
        // Not an argument, as everybody can see those.
        let place = format!("{}:{}", self.port, self.token);
        let env = BTreeMap::from([(PLACE.to_owned(), place)]);
        if over_acp {
            McpServerConfig::Acp {
                name,
                command,
                args,
                env,
            }
        } else {
            McpServerConfig::Stdio {
                name,
                command,
                args,
                env,
            }
        }
    }

    /// Take answers until the result is dropped.
    pub fn wait(self: &Arc<Self>) -> Waiting {
        *self.lock() = State {
            is_open: true,
            ..State::default()
        };
        Waiting(Arc::clone(self))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("answer")
    }

    fn hand_in(&self, input: JsonObject) -> Result<&'static str, String> {
        let mut state = self.lock();
        if !state.is_open {
            return Err("Nobody waits for this answer: write it as text.".into());
        }
        match self.schema.check(input) {
            Ok(answer) => {
                state.answer = Some(answer);
                Ok("The answer was handed in.")
            }
            Err(problem) => {
                let told = format!(
                    "The answer does not match the schema. Correct it and call the tool again.\n\
                     {problem}"
                );
                state.problem = Some(problem);
                Err(told)
            }
        }
    }
}

/// A prompt that waits for its answer.
pub(crate) struct Waiting(Arc<AnswerTool>);

impl Waiting {
    pub fn is_answered(&self) -> bool {
        self.0.lock().answer.is_some()
    }

    /// The last answer that matched, or else what was wrong with the last one.
    pub fn end(self) -> Result<Value, Option<String>> {
        let mut state = self.0.lock();
        state.answer.take().ok_or_else(|| state.problem.take())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        *self.0.lock() = State::default();
    }
}

/// Whether an agent's call is one of the tool, in the form that Claude Code or Codex gives it. The
/// title alone does not tell: that of a command is the command.
pub(crate) fn is_the_tool(call: &ToolCallEntry) -> bool {
    let input = call.raw_input.as_deref().unwrap_or_default();
    let input: Value = serde_json::from_str(input).unwrap_or_default();
    let is_diff = |block: &ToolCallBlock| matches!(block, ToolCallBlock::Diff { .. });
    if !call.locations.is_empty() || call.blocks.iter().any(is_diff) {
        return false;
    }
    if call.title == format!("mcp__{SERVER}__{TOOL}") {
        return call.kind.as_deref() == Some("other");
    }
    call.title == format!("{SERVER}: {TOOL}")
        && input["server"] == SERVER
        && input["tool"] == TOOL
        && input.get("command").is_none()
}

type Tools = Arc<Mutex<HashMap<String, Weak<AnswerTool>>>>;

/// The tools that agents have now.
pub(crate) struct Answers {
    /// Asked for at the start, as an update can replace the file.
    program: Option<PathBuf>,
    port: OnceCell<u16>,
    /// By their token.
    tools: Tools,
}

impl Answers {
    pub fn new() -> Self {
        Self {
            program: std::env::current_exe().ok(),
            port: OnceCell::new(),
            tools: Tools::default(),
        }
    }

    pub async fn tool(&self, schema: Arc<Schema>) -> Result<Arc<AnswerTool>> {
        let listening = self.port.get_or_try_init(|| async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let port = listener.local_addr()?.port();
            tokio::spawn(listen(listener, Arc::downgrade(&self.tools)));
            std::io::Result::Ok(port)
        });
        let tool = Arc::new(AnswerTool {
            schema,
            program: self.program.clone().context("where is this program?")?,
            port: *listening.await.context("could not wait for answers")?,
            token: random_token()?,
            state: Mutex::default(),
        });
        let mut tools = self.tools.lock().expect("tools");
        tools.retain(|_, tool| tool.strong_count() > 0);
        tools.insert(tool.token.clone(), Arc::downgrade(&tool));
        Ok(tool)
    }
}

async fn listen(listener: TcpListener, tools: Weak<Mutex<HashMap<String, Weak<AnswerTool>>>>) {
    loop {
        let connection = listener.accept().await;
        let Some(tools) = tools.upgrade() else {
            return;
        };
        match connection {
            Ok((connection, _)) => {
                tokio::spawn(serve(connection, tools));
            }
            // Out of files, for example.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Serve the tool whose token comes first.
async fn serve(connection: TcpStream, tools: Tools) -> Result<()> {
    let _ = connection.set_nodelay(true);
    let (read, write) = connection.into_split();
    let mut read = BufReader::new(read);
    let mut token = String::new();
    let mut start = (&mut read).take(100);
    tokio::time::timeout(HELLO_LIMIT, start.read_line(&mut token)).await??;
    let tool = {
        let tools = tools.lock().expect("tools");
        tools.get(token.trim_end()).and_then(Weak::upgrade)
    };
    if let Some(tool) = tool {
        Server(tool).serve((read, write)).await?.waiting().await?;
    }
    Ok(())
}

/// `agentpool-mcp answer`: a connection to where the answer is waited for.
pub fn connect() -> Result<std::net::TcpStream> {
    let place = std::env::var(PLACE).ok();
    let place = place.as_ref().and_then(|place| place.split_once(':'));
    let Some((port, token)) = place else {
        bail!("`answer` is only for agents that were asked with a `schema`");
    };
    let mut server = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port.parse()?))?;
    std::io::Write::write_all(&mut server, format!("{token}\n").as_bytes())?;
    Ok(server)
}

struct Server(Arc<AnswerTool>);

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools().build();
        let version = env!("CARGO_PKG_VERSION");
        ServerConfig::new(capabilities).with_server_info(Implementation::new(SERVER, version))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let description = "Hand in your answer. If you call it again, the last one counts.";
        let tool = Tool::new(TOOL, description, Arc::clone(&self.0.schema.input));
        // Codex asks for permission if a tool may change something.
        let changes_nothing = ToolAnnotations::new().read_only(true).open_world(false);
        Ok(ListToolsResult::with_all_items(vec![
            tool.with_annotations(changes_nothing),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let content = |text: String| vec![ContentBlock::text(text)];
        let result = match self.0.hand_in(request.arguments.unwrap_or_default()) {
            Ok(done) => CallToolResult::success(content(done.into())),
            Err(problem) => CallToolResult::error(content(problem)),
        };
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use agentpool_core::thread::ToolCallEntry;
    use serde_json::{Value, json};

    use super::is_the_tool;

    #[test]
    fn only_the_tool_itself_needs_no_permission() {
        let is_it = |title: &str, kind: &str, input: Value| {
            is_the_tool(&ToolCallEntry::new(
                "1".into(),
                title.into(),
                Some(kind.into()),
                "pending".into(),
                Vec::new(),
                Vec::new(),
                Some(input.to_string()),
                None,
                false,
            ))
        };
        let (claude, codex) = ("mcp__agentpool-answer__answer", "agentpool-answer: answer");
        let input = json!({ "count": 1 });
        let call = json!({ "server": "agentpool-answer", "tool": "answer", "arguments": input });
        assert!(is_it(claude, "other", input.clone()));
        assert!(is_it(codex, "execute", call.clone()));
        // The caller's schema can have such a field.
        assert!(is_it(claude, "other", json!({ "command": "ls" })));

        assert!(!is_it(claude, "execute", json!({ "command": claude })));
        assert!(!is_it(codex, "execute", json!({ "command": codex })));
        assert!(!is_it("agentpool-answer/answer", "other", call.clone()));
        assert!(!is_it("mcp__other__answer", "other", call));
        let other = json!({ "server": "other", "tool": "answer", "arguments": {} });
        assert!(!is_it(codex, "execute", other));
    }
}
