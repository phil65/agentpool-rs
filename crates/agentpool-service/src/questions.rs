//! What an agent asks during a turn (a permission, a form, a link), as an MCP elicitation and back.

use std::collections::HashSet;

use agentpool_core::services::agent::{
    ElicitationDecision, ElicitationModeUi, PendingElicitation, PendingPermission,
    PermissionDecision, ToolCallBlock,
};
use agentpool_core::shell::command_from_raw_input;
use agentpool_core::thread::ToolCallEntry;
use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value, json};

use crate::answers::is_the_tool;

/// The one field of a permission's form.
const DECISION: &str = "decision";
/// How much of a tool call a question shows, in characters.
const MAX_ABOUT: usize = 4000;

/// Something the agent waits for.
#[derive(Debug, Clone)]
pub enum Question {
    Permission(Permission),
    Elicitation(PendingElicitation),
}

#[derive(Debug, Clone)]
pub struct Permission {
    request: PendingPermission,
    tool: Option<Box<Tool>>,
}

/// The tool call a permission is about, for programs.
#[derive(Debug, Clone)]
struct Tool {
    /// Its title, kind, input and files.
    about: Value,
    command: Option<String>,
}

impl From<PendingPermission> for Permission {
    fn from(request: PendingPermission) -> Self {
        let tool = None;
        Self { request, tool }
    }
}

impl std::ops::Deref for Permission {
    type Target = PendingPermission;

    fn deref(&self) -> &PendingPermission {
        &self.request
    }
}

/// The answer in the terms of the agent's connection.
#[derive(Debug, Clone)]
pub enum Reply {
    Permission(PermissionDecision),
    Elicitation(ElicitationDecision),
}

impl Question {
    /// Say what `call`, which the permission is about, will do: the title alone can be as little as
    /// "Run command?".
    pub(crate) fn explain(&mut self, call: &ToolCallEntry) {
        let Self::Permission(permission) = self else {
            return;
        };
        permission.tool = Some(Box::new(Tool {
            about: describe_call(call),
            command: command_of(call),
        }));
        let permission = &mut permission.request;
        if permission.command.is_none() {
            let about = about_call(call, &permission.title);
            let description = permission.description.get_or_insert_default();
            if !about.is_empty() && !description.contains(&about) {
                if !description.is_empty() {
                    description.push_str("\n\n");
                }
                description.push_str(&about);
            }
        }
    }

    pub(crate) fn id(&self) -> u64 {
        match self {
            Self::Permission(permission) => permission.request_id,
            Self::Elicitation(elicitation) => elicitation.request_id,
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Permission(permission) => permission_text(permission),
            Self::Elicitation(elicitation) => elicitation.message.clone(),
        }
    }

    /// What it says, with who asks.
    pub fn message(&self, agent: &str) -> String {
        match self {
            Self::Permission(_) => format!("{agent} asks for permission: {}", self.text()),
            Self::Elicitation(_) => format!("{agent}: {}", self.text()),
        }
    }

    /// The question for a program.
    pub(crate) fn describe(&self) -> Map<String, Value> {
        let mut about = match self {
            Self::Permission(permission) => {
                let options = permission.options.iter().map(|option| {
                    json!({ "id": option.option_id, "name": option.name, "allows": option.is_allow })
                });
                let mut about =
                    json!({ "kind": "permission", "options": options.collect::<Vec<_>>() });
                if let Some(tool) = &permission.tool {
                    about["tool"] = tool.about.clone();
                    if let Some(command) = &tool.command {
                        about["command"] = json!(command);
                    }
                }
                if let Some(command) = &permission.command {
                    about["command"] = json!(command.command);
                }
                about
            }
            Self::Elicitation(elicitation) => match &elicitation.mode {
                ElicitationModeUi::Url { url, .. } => json!({ "kind": "link", "url": url }),
                ElicitationModeUi::Form { schema } => {
                    json!({ "kind": "form", "schema": schema })
                }
            },
        };
        about["message"] = json!(self.text());
        match about {
            Value::Object(about) => about,
            _ => Map::new(),
        }
    }

    /// The client's `ElicitResult` that means the same as the answer of a program: the ID of an
    /// option, the values of a form, or yes or no.
    pub(crate) fn result_of(&self, answer: &Value) -> Result<Value> {
        let accept = |content: Value| json!({ "action": "accept", "content": content });
        match (self, answer) {
            (_, Value::Bool(false)) => Ok(json!({ "action": "decline" })),
            (Self::Permission(permission), answer) => {
                let options = &permission.options;
                let option = match answer {
                    Value::Bool(_) => options.iter().find(|option| option.allows_once),
                    answer => options.iter().find(|option| answer == &option.option_id),
                };
                let option = option.with_context(|| {
                    let known: Vec<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
                    format!(
                        "{answer} is no answer to this permission. It can be the ID of an option \
                         ({}), true to allow it once or false.",
                        known.join(", ")
                    )
                })?;
                Ok(accept(json!({ DECISION: option.option_id })))
            }
            (Self::Elicitation(_), Value::Bool(_)) if self.is_link() => Ok(accept(json!({}))),
            (Self::Elicitation(elicitation), answer) => {
                if let ElicitationModeUi::Form { schema } = &elicitation.mode
                    && answer.is_object()
                {
                    check_form(schema, answer)?;
                    return Ok(accept(answer.clone()));
                }
                bail!(
                    "{answer} is no answer to this question. It can be an object with the \
                     values of a form, true once a link was opened, or false to decline."
                )
            }
        }
    }

    /// The parameters of the `elicitation/create` request that asks `agent`'s question.
    pub fn params(&self, agent: &str) -> Value {
        match self {
            Self::Permission(permission) => {
                let choices: Vec<Value> = permission
                    .options
                    .iter()
                    .map(|option| json!({ "const": option.option_id, "title": option.name }))
                    .collect();
                json!({
                    "mode": "form",
                    "message": self.message(agent),
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            DECISION: { "type": "string", "title": "Decision", "oneOf": choices }
                        },
                        "required": [DECISION],
                    }
                })
            }
            Self::Elicitation(elicitation) => {
                let message = self.message(agent);
                match &elicitation.mode {
                    ElicitationModeUi::Url {
                        url,
                        elicitation_id,
                    } => json!({
                        "mode": "url",
                        "message": message,
                        "url": url,
                        "elicitationId": elicitation_id,
                    }),
                    ElicitationModeUi::Form { schema } => json!({
                        "mode": "form",
                        "message": message,
                        "requestedSchema": schema,
                    }),
                }
            }
        }
    }

    /// Read the client's `ElicitResult`. Everything but a complete answer is a refusal.
    pub(crate) fn reply(&self, result: &Value) -> Reply {
        let action = result.get("action").and_then(Value::as_str);
        let content = result.get("content").and_then(Value::as_object);
        match self {
            Self::Permission(permission) => {
                let chosen = content
                    .and_then(|content| content.get(DECISION))
                    .and_then(Value::as_str)
                    .filter(|id| permission.options.iter().any(|o| o.option_id == *id));
                match (action, chosen) {
                    (Some("accept"), Some(id)) => {
                        Reply::Permission(PermissionDecision::Selected(id.to_owned()))
                    }
                    (Some("cancel"), _) => Reply::Permission(PermissionDecision::Cancelled),
                    _ => self.refusal(),
                }
            }
            Self::Elicitation(elicitation) => {
                Reply::Elicitation(match (action, &elicitation.mode) {
                    (Some("accept"), ElicitationModeUi::Url { .. }) => {
                        ElicitationDecision::Accept(Map::new())
                    }
                    (Some("accept"), ElicitationModeUi::Form { schema }) => {
                        let Ok(values) = check_form(schema, &result["content"]) else {
                            return self.refusal();
                        };
                        ElicitationDecision::Accept(values.clone())
                    }
                    (Some("cancel"), _) => ElicitationDecision::Cancel,
                    _ => ElicitationDecision::Decline,
                })
            }
        }
    }

    /// The answer when nobody can be asked or the user says no: one refusal, not a lasting rule,
    /// and never an option whose meaning is not known.
    pub(crate) fn refusal(&self) -> Reply {
        match self {
            Self::Permission(permission) => {
                let refusal = permission.options.iter().find(|option| option.refuses_once);
                Reply::Permission(refusal.map_or(PermissionDecision::Cancelled, |option| {
                    PermissionDecision::Selected(option.option_id.clone())
                }))
            }
            Self::Elicitation(_) => Reply::Elicitation(ElicitationDecision::Decline),
        }
    }

    /// The answer when the turn is cancelled.
    pub(crate) fn cancelled(&self) -> Reply {
        match self {
            Self::Permission(_) => Reply::Permission(PermissionDecision::Cancelled),
            Self::Elicitation(_) => Reply::Elicitation(ElicitationDecision::Cancel),
        }
    }

    /// Yes to this one request, if it is for permission to hand in an answer: that is what the
    /// caller has asked for, and it changes nothing.
    pub(crate) fn yes_to_answer(&self, call: &ToolCallEntry) -> Option<Reply> {
        let Self::Permission(permission) = self else {
            return None;
        };
        if permission.command.is_some() || !is_the_tool(call) {
            return None;
        }
        let yes = permission
            .options
            .iter()
            .find(|option| option.allows_once)?;
        let yes = PermissionDecision::Selected(yes.option_id.clone());
        Some(Reply::Permission(yes))
    }

    /// Whether answering means to open a link, not to fill in a form.
    pub fn is_link(&self) -> bool {
        matches!(
            self,
            Self::Elicitation(PendingElicitation {
                mode: ElicitationModeUi::Url { .. },
                ..
            })
        )
    }
}

fn check_form<'a>(schema: &Value, answer: &'a Value) -> Result<&'a Map<String, Value>> {
    let values = answer
        .as_object()
        .context("Answer with an object or false to decline.")?;
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| anyhow::anyhow!("Invalid form schema: {error}"))?;
    validator
        .validate(answer)
        .map_err(|error| anyhow::anyhow!("The answer does not fit the form: {error}"))?;
    Ok(values)
}

fn permission_text(permission: &PendingPermission) -> String {
    let mut text = permission.title.clone();
    if let Some(description) = &permission.description {
        text.push_str(&format!("\n{description}"));
    }
    if let Some(command) = &permission.command {
        text.push_str(&format!("\n\n{}", command.command));
        if let Some(cwd) = &command.cwd {
            text.push_str(&format!("\n(in {})", cwd.display()));
        }
    }
    text
}

/// What a tool call runs, if it is a command.
fn command_of(call: &ToolCallEntry) -> Option<String> {
    command_from_raw_input(call.raw_input.as_deref()?)
}

/// What the agent says of a tool call in its input: Claude Code's `description`, Antigravity's
/// `toolSummary`.
fn summary_of(call: &ToolCallEntry) -> Option<String> {
    let input: Value = serde_json::from_str(call.raw_input.as_deref()?).ok()?;
    let summary = input
        .get("description")
        .or_else(|| input.get("toolSummary"));
    summary?.as_str().map(str::to_owned)
}

fn describe_call(call: &ToolCallEntry) -> Value {
    let mut about = json!({ "title": call.title });
    if let Some(kind) = &call.kind {
        about["kind"] = json!(kind);
    }
    if let Some(input) = &call.raw_input {
        about["input"] = serde_json::from_str(input).unwrap_or_else(|_| json!(input));
    }
    if !call.locations.is_empty() {
        let files = call.locations.iter().map(|location| &location.path);
        about["files"] = json!(files.collect::<Vec<_>>());
    }
    about
}

/// The command, the changes or else the input of a tool call, without repeating the question's title.
fn about_call(call: &ToolCallEntry, title: &str) -> String {
    let command = command_of(call);
    let patches: Vec<&str> = call
        .blocks
        .iter()
        .filter_map(|block| match block {
            ToolCallBlock::Diff { patch, .. } => patch.as_deref(),
            _ => None,
        })
        .collect();
    let paths: Vec<String> = call
        .locations
        .iter()
        .map(|location| location.path.display().to_string())
        .collect();
    let mut about = vec![title.to_owned(), call.title.clone()];
    if let Some(command) = command {
        about.extend(summary_of(call));
        about.push(command);
    } else if !patches.is_empty() {
        about.extend(patches.into_iter().map(str::to_owned));
    } else if !paths.is_empty() {
        about.push(paths.join("\n"));
    } else if let Some(input) = &call.raw_input {
        about.push(input.clone());
    }
    let mut said = HashSet::new();
    about.retain(|line| said.insert(line.clone()));
    let about = about[1..].join("\n");
    let about = about.trim();
    match about.char_indices().nth(MAX_ABOUT) {
        Some((end, _)) => format!(
            "{}\n[cut off here: {} characters in all]",
            &about[..end],
            about.chars().count()
        ),
        None => about.to_owned(),
    }
}

#[cfg(test)]
pub mod tests {
    use agentpool_core::services::agent::PermissionOptionUi;

    use super::*;

    pub fn permission() -> Question {
        let option = |id: &str, is_allow| PermissionOptionUi {
            option_id: id.into(),
            name: id.to_uppercase(),
            is_allow,
            allows_once: id == "once",
            refuses_once: id == "no",
        };
        let request = PendingPermission {
            request_id: 7,
            title: "Run a command".into(),
            description: None,
            options: vec![
                option("unknown kind", false),
                option("once", true),
                option("never", false),
                option("no", false),
            ],
            tool_call_id: None,
            command: None,
        };
        Question::Permission(request.into())
    }

    fn selected(reply: &Reply) -> Option<&str> {
        match reply {
            Reply::Permission(PermissionDecision::Selected(id)) => Some(id),
            _ => None,
        }
    }

    #[test]
    fn only_a_named_option_allows() {
        let question = permission();
        let answer = |value: Value| question.reply(&value);
        let once = answer(json!({ "action": "accept", "content": { "decision": "once" } }));
        assert_eq!(selected(&once), Some("once"));
        for refused in [
            json!({ "action": "accept" }),
            json!({ "action": "accept", "content": { "decision": "ONCE" } }),
            json!({ "action": "decline", "content": { "decision": "once" } }),
            json!({}),
        ] {
            assert_eq!(selected(&answer(refused.clone())), Some("no"), "{refused}");
        }
        assert!(matches!(
            answer(json!({ "action": "cancel" })),
            Reply::Permission(PermissionDecision::Cancelled)
        ));
    }

    #[test]
    fn a_command_is_said_in_words_and_once() {
        let command = "ls ../other || true";
        // As Antigravity sends it.
        let input = json!({ "CommandLine": command, "WaitMs": 5000, "toolSummary": "Look around" });
        let call = ToolCallEntry::new(
            "call".into(),
            command.into(),
            Some("execute".into()),
            "pending".into(),
            Vec::new(),
            Vec::new(),
            Some(input.to_string()),
            None,
            false,
        );
        let mut question = permission();
        if let Question::Permission(permission) = &mut question {
            permission.request.title = command.into();
        }
        question.explain(&call);
        assert_eq!(
            question.message("Gemini"),
            "Gemini asks for permission: ls ../other || true\nLook around"
        );
        assert_eq!(question.describe()["command"], command);
    }

    #[test]
    fn without_a_plain_no_the_request_is_cancelled() {
        let mut question = permission();
        if let Question::Permission(permission) = &mut question {
            permission
                .request
                .options
                .retain(|option| option.option_id != "no");
        }
        assert!(matches!(
            question.refusal(),
            Reply::Permission(PermissionDecision::Cancelled)
        ));
    }

    #[test]
    fn a_form_comes_back_with_the_types_of_its_fields() {
        let schema = json!({
            "type": "object",
            "title": "Copies",
            "description": "Choose a count.",
            "required": ["count"],
            "properties": {
                "count": { "type": "integer", "minimum": 1, "default": 2 },
                "sure": { "type": "boolean" }
            }
        });
        let question = Question::Elicitation(PendingElicitation {
            request_id: 1,
            message: "How many?".into(),
            mode: ElicitationModeUi::Form {
                schema: schema.clone(),
            },
        });
        let params = question.params("Codex");
        assert_eq!(params["message"], "Codex: How many?");
        assert_eq!(params["requestedSchema"], schema);
        assert_eq!(question.describe()["schema"], schema);
        for answer in [
            json!({}),
            json!({ "count": 0 }),
            json!({ "count": 3, "sure": "yes" }),
        ] {
            assert!(question.result_of(&answer).is_err());
            let reply = question.reply(&json!({ "action": "accept", "content": answer }));
            assert!(matches!(
                reply,
                Reply::Elicitation(ElicitationDecision::Decline)
            ));
        }
        let answer = json!({ "count": 3, "sure": false });
        let reply = question.reply(&question.result_of(&answer).unwrap());
        let Reply::Elicitation(ElicitationDecision::Accept(values)) = reply else {
            panic!("expected an answer");
        };
        assert_eq!(Value::Object(values), answer);
    }
}
