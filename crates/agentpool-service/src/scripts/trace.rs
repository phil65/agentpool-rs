//! Append-only observations. A reader's cursor belongs to the reader, never to the script.
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use anyhow::Result;
use chrono::{SecondsFormat, Utc};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use script_engine::{Event, Point};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{How, Script, Scripts, State};
use crate::agent::Prompt;
use crate::{mask, record};

pub const NAME: &str = "script_trace";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Script ID from running_prompts or run_script.
    id: String,
    /// Last seq already read. Omit or give zero for the first page with source.
    after: Option<usize>,
    /// Wait up to this many milliseconds for another entry or the end.
    wait: Option<u64>,
}

pub fn tool() -> Tool {
    Tool::new(
        NAME,
        "Watch a running script or read its calls, results and show updates after it ends. \
         Pass next as after to continue from the last entry, with wait in milliseconds to follow along.",
        schema_for_type::<Request>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

impl State {
    pub(super) fn status(&self) -> &'static str {
        match self.end.as_ref().map(|end| end.how) {
            None => "running",
            Some(How::Finished) => "finished",
            Some(How::Failed) => "failed",
            Some(How::Cancelled) => "cancelled",
        }
    }
}

impl Scripts {
    pub async fn trace(&self, request: Request) -> Result<String> {
        let script = self.find(&request.id)?;
        let after = request.after.unwrap_or_default();
        if let Some(ms) = request.wait.filter(|ms| *ms > 0) {
            let ready = script.until(|state| state.trace.seq > after || state.end.is_some());
            let _ = tokio::time::timeout(Duration::from_millis(ms), ready).await;
        }
        let mut page = {
            let state = script.lock();
            let mut page = state.trace.page(after, state.status())?;
            if after == 0
                && let Some(hash) = &state.trace.source_hash
            {
                page["source_hash"] = json!(hash);
            }
            page
        };
        if after == 0 {
            page["source"] = json!(script.code.as_ref());
            // The same for every entry of a script.
            page["origin"] = script.origin();
        }
        // A key may have become known since the call.
        mask::value(&mut page);
        Ok(page.to_string())
    }
}

// Long-running programs can log indefinitely. Keep the latest entries in that case.
// Serialized entries cost close to the bytes charged to Kept, even for wide objects.
const TRACE_BYTES: usize = 32 << 20;
const PAGE_BYTES: usize = 512 << 10;
const TEXT_BYTES: usize = 4_000;
const VALUE_BYTES: usize = 40_000;

#[derive(Default)]
pub(super) struct Trace {
    source_hash: Option<String>,
    seq: usize,
    entries: VecDeque<String>,
    bytes: usize,
    open: BTreeMap<u64, Call>,
}

#[derive(Default)]
struct Call {
    fields: Value,
    prompts: Vec<Asked>,
}

struct Asked {
    agent: String,
    model: Option<String>,
    session: Option<String>,
    record: record::Shared,
}

impl Asked {
    fn describe(&self) -> Value {
        let record = self.record.lock();
        let mut ask = json!({"agent": self.agent});
        if let Some(model) = record.model.as_ref().or(self.model.as_ref()) {
            ask["model"] = json!(model);
        }
        if let Some(session) = record.session.as_ref().or(self.session.as_ref()) {
            ask["session"] = json!(session);
        }
        let tokens = &record.breakdown;
        for (name, count) in [
            ("input", tokens.input_tokens),
            ("output", tokens.output_tokens),
            ("cache_read", tokens.cached_read_tokens),
            ("cache_write", tokens.cached_write_tokens),
        ] {
            if let Some(count) = count {
                ask["usage"][name] = json!(count);
            }
        }
        ask
    }
}

fn at_point(name: &str, point: Point<'_>) -> Value {
    let mut fields = json!({"name":name, "line":point.site.0, "column":point.site.1,
        "step":point.step, "visit":point.visit});
    if let Some(parent) = point.parent {
        fields["parent"] = json!(parent);
    }
    fields
}

impl Script {
    pub(super) fn trace(&self, event: Event<'_>) {
        let mut state = self.lock();
        if state.end.is_some() {
            return;
        }
        let trace = &mut state.trace;
        match event {
            Event::Source { source_hash } => {
                trace.source_hash = Some(source_hash.to_owned());
                return;
            }
            Event::Branch(point) | Event::Round(point) | Event::Catch(point) => {
                let name = match event {
                    Event::Branch(_) => "branch",
                    Event::Round(_) => "round",
                    _ => "catch",
                };
                trace.push(at_point(name, point));
            }
            Event::Visit {
                point,
                via,
                function,
                args,
            } => {
                let mut fields = at_point("visit", point);
                fields["via"] = json!(via);
                if let Some(function) = function {
                    fields["function"] = json!(function);
                }
                if let Some(args) = args {
                    fields["args"] = json!(args);
                }
                trace.push(fields);
            }
            Event::CallStarted {
                id,
                name,
                site,
                args,
                visit,
                parent,
                step,
            } => {
                // Bookkeeping of the helpers for questions and events, no call of the program.
                if matches!(name, "__open" | "__stop" | "__take") {
                    return;
                }
                let (name, input) = input_of(name, args);
                let mut fields = json!({"id": format!("c{id}"), "name": name});
                if let Some((line, column)) = site {
                    fields["line"] = json!(line);
                    fields["column"] = json!(column);
                }
                if let Some(visit) = visit {
                    fields["visit"] = json!(visit);
                }
                if let Some(parent) = parent {
                    fields["parent"] = json!(parent);
                }
                if let Some(step) = step {
                    fields["step"] = json!(step);
                }
                if name == "show" {
                    fields["id"] = args.first().cloned().unwrap_or_default();
                    fields["data"] = input;
                } else {
                    fields["start"] = now();
                    trace.open.insert(
                        id,
                        Call {
                            fields: fields.clone(),
                            ..Call::default()
                        },
                    );
                    fields["input"] = input;
                }
                trace.push(fields);
            }
            Event::CallEnded { id, result } => {
                let Some(call) = trace.open.remove(&id) else {
                    // A show or update is already complete at its call site.
                    return;
                };
                trace.end(call, result);
            }
            _ => return,
        }
        drop(state);
        self.changed.send_replace(());
    }

    pub(super) fn origin(&self) -> Value {
        let mut origin = json!({"script": self.id});
        for (key, value) in [
            ("client", &self.client),
            ("session", &self.session),
            ("hook", &self.hook),
        ] {
            if let Some(value) = value {
                origin[key] = json!(value);
            }
        }
        if let Some(caller) = &self.prompt_caller {
            origin["prompt"] = json!(caller);
        }
        origin
    }
}

fn now() -> Value {
    Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// Name the public helper and unwrap its request. Leave the bookkeeping arguments
/// of the question and event loops out of the public request.
fn input_of<'a>(name: &'a str, args: &'a [Value]) -> (&'a str, Value) {
    let get = |i: usize| args.get(i).cloned().unwrap_or_default();
    match name {
        "__show" => ("show", get(1)),
        "__keep" => ("keep", json!({"path": get(0)})),
        "__restore" => ("restore", json!({"path": get(0), "id": get(1)})),
        "__log" => ("console.log", get(0)),
        "__emit" => ("emit", json!({"name": get(0), "data": get(1)})),
        "__next" => ("event", json!({"names": get(0), "timeout": get(2)})),
        "__mcp" => (
            "mcp",
            json!({"server": get(0), "tool": get(1), "args": get(2)}),
        ),
        "__tool" if get(2) == true => ("run", get(1)),
        "__tool" => (
            args.first().and_then(Value::as_str).unwrap_or("tool"),
            get(1),
        ),
        _ => (
            name.trim_start_matches("__"),
            match args {
                [one] => one.clone(),
                [request, _] if name == "__ask" => request.clone(),
                _ => Value::Array(args.to_vec()),
            },
        ),
    }
}

impl Trace {
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn child(&mut self, id: u64, script: &str) {
        if let Some(call) = self.open.get_mut(&id) {
            call.fields["run"] = json!({"script": script});
        }
    }

    pub(super) fn prompt(&mut self, id: u64, agent: &str, prompt: &Prompt, parallel: bool) {
        if let Some(call) = self.open.get_mut(&id) {
            if !parallel {
                // A fallback replaces an unsuccessful pick.
                call.prompts.clear();
            }
            call.prompts.push(Asked {
                agent: agent.to_owned(),
                model: prompt
                    .options
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                session: prompt.session.clone(),
                record: prompt.record.clone(),
            });
        }
    }

    fn end(&mut self, call: Call, result: Result<&Value, &str>) {
        let mut fields = call.fields;
        fields["end"] = now();
        match result {
            Ok(value) => fields["result"] = value.clone(),
            Err(error) => fields["error"] = json!(error),
        }
        match call.prompts.as_slice() {
            [] => {}
            [one] => fields["ask"] = one.describe(),
            many => fields["ask"] = many.iter().map(Asked::describe).collect(),
        }
        self.push(fields);
    }

    // Cancellation may reach the waiter before the interpreter drops its pending work.
    pub(super) fn finish(&mut self) {
        for call in std::mem::take(&mut self.open).into_values() {
            self.end(call, Err("The call was cancelled."));
        }
    }

    fn push(&mut self, mut fields: Value) {
        self.seq += 1;
        fields["seq"] = json!(self.seq);
        mask::value(&mut fields);
        shorten(&mut fields);
        let entry = fields.to_string();
        self.bytes += entry.len();
        self.entries.push_back(entry);
        while self.bytes > TRACE_BYTES {
            let Some(entry) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= entry.len();
        }
    }

    fn page(&self, after: usize, state: &str) -> Result<Value> {
        let first = self.seq - self.entries.len();
        let mut next = after.max(first);
        let mut entries = Vec::<Value>::new();
        let mut bytes = 0;
        for entry in self.entries.iter().skip(next - first) {
            if !entries.is_empty() && bytes + entry.len() > PAGE_BYTES {
                break;
            }
            entries.push(serde_json::from_str(entry)?);
            bytes += entry.len();
            next += 1;
        }
        Ok(json!({"entries": entries, "next": next, "state": state}))
    }
}

/// Mask first, then shorten individual strings. Bound even an array of small values.
fn shorten(entry: &mut Value) {
    let mut cut = Vec::new();
    for field in [
        "input", "result", "error", "data", "ask", "args", "function",
    ] {
        let Some(value) = entry.get_mut(field) else {
            continue;
        };
        let before = cut.len();
        shorten_text(value, field, &mut cut);
        if value.to_string().len() > VALUE_BYTES || cut.len() - before > 100 {
            cut.truncate(before);
            cut.push(field.to_owned());
            *value = Value::String(script_engine::cut(&value.to_string(), VALUE_BYTES));
        }
    }
    if !cut.is_empty() {
        entry["cut"] = json!(cut);
    }
}

fn shorten_text(value: &mut Value, path: &str, cut: &mut Vec<String>) {
    match value {
        Value::String(text) if text.len() > TEXT_BYTES => {
            *text = script_engine::cut(text, TEXT_BYTES);
            cut.push(path.to_owned());
        }
        Value::Object(map) => {
            for (name, child) in map {
                shorten_text(child, &format!("{path}.{name}"), cut);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter_mut().enumerate() {
                shorten_text(child, &format!("{path}[{index}]"), cut);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn waiting_readers_wake_on_calls_and_on_the_end() {
        let scripts = Scripts::default();
        let script = Arc::new(Script::new(String::new(), None, None));
        scripts.add(&script).unwrap();
        let read = |after| {
            scripts.trace(Request {
                id: script.id.clone(),
                after: Some(after),
                wait: Some(60_000),
            })
        };
        let first = read(0);
        tokio::pin!(first);
        assert!(futures_util::poll!(&mut first).is_pending());
        script.trace(Event::CallStarted {
            id: 1,
            name: "__sleep",
            site: Some((2, 1)),
            visit: None,
            parent: None,
            step: None,
            args: &[json!(500)],
        });
        let page: Value = serde_json::from_str(&first.await.unwrap()).unwrap();
        assert_eq!(page["state"], "running");
        assert_eq!(page["next"], 1);
        let last = read(1);
        let past = read(2);
        tokio::pin!(last, past);
        assert!(futures_util::poll!(&mut last).is_pending());
        assert!(futures_util::poll!(&mut past).is_pending());
        script.end(How::Cancelled, Err("cancelled".into()));
        let page: Value = serde_json::from_str(&last.await.unwrap()).unwrap();
        assert_eq!(page["state"], "cancelled");
        assert_eq!(page["entries"][0]["id"], "c1");
        assert!(page["entries"][0]["error"].is_string());
        let page: Value = serde_json::from_str(&past.await.unwrap()).unwrap();
        assert_eq!(page["entries"], json!([]));
        assert_eq!(page["state"], "cancelled");
    }

    #[tokio::test]
    async fn masks_before_cutting_and_accounts_for_trace_storage() {
        let secret = "secret-in-a-trace-64729";
        mask::remember(secret);
        let scripts = Scripts::default();
        let script = Arc::new(Script::new(secret.into(), None, None));
        scripts.add(&script).unwrap();
        let prompt = format!(
            "{}{}{}",
            "x".repeat(TEXT_BYTES - 10),
            secret,
            "🙂".repeat(200)
        );
        script.trace(Event::CallStarted {
            id: 1,
            name: "__ask",
            site: None,
            visit: None,
            parent: None,
            step: None,
            args: &[json!({"prompt": prompt})],
        });
        script.trace(Event::CallEnded {
            id: 1,
            result: Err(secret),
        });
        script.end(How::Failed, Err("failed".into()));
        let text = scripts
            .trace(Request {
                id: script.id.clone(),
                after: None,
                wait: None,
            })
            .await
            .unwrap();
        assert!(!text.contains("secret-in"));
        let page: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(page["source"], "[keyring]");
        assert_eq!(page["entries"][0]["cut"], json!(["input.prompt"]));
        assert_eq!(page["entries"][1]["error"], "[keyring]");
        assert!(script.lock().end.as_ref().unwrap().bytes > TEXT_BYTES);
    }
}
