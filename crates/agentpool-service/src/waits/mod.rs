//! Server-owned waits. A call (or a script) only subscribes to the result.
//! Dropping the race at the deadline also drops in-flight requests and gh children.

mod ci;
mod local;
mod web;

use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use chrono::{SecondsFormat, Utc};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::Tool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::events::{Events, WAIT_ENDED};

pub const NAME: &str = "wait_for";
pub const CALL_LIMIT: Duration = Duration::from_secs(90);
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) fn tool() -> Tool {
    Tool::new(
        NAME,
        r#"Replace a shell polling loop or `gh pr checks --watch` with one server wait. Give one or more sources (first wins) and a timeout in ms, e.g. {"ci":{"repo":"owner/name","pr":98},"timeout":1800000}. On "still waiting", call again with just the id."#,
        schema_for_type::<Request>(),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Join a running wait or read its result. Give only this field.
    id: Option<String>,
    /// Required for a new wait, in milliseconds. Timeout returns the last observations.
    timeout: Option<u64>,
    label: Option<String>,
    ci: Option<ci::Ci>,
    process: Option<local::Process>,
    file: Option<local::File>,
    http: Option<web::Http>,
    package: Option<web::Package>,
}

enum Probe {
    Ci(ci::Ci),
    Process(local::Process),
    File(local::Log),
    Http(web::Endpoint),
    Package(web::Endpoint),
}

enum Observation {
    Pending(Value),
    Matched(Value),
}

impl Probe {
    fn name(&self) -> &'static str {
        match self {
            Self::Ci(_) => "ci",
            Self::Process(_) => "process",
            Self::File(_) => "file",
            Self::Http(_) => "http",
            Self::Package(_) => "package",
        }
    }

    async fn run(mut self, wait: &Wait) -> Result<Value> {
        let name = self.name();
        let interval = match self {
            Self::File(_) | Self::Process(_) => Duration::from_millis(500),
            Self::Http(_) => Duration::from_secs(2),
            Self::Ci(_) | Self::Package(_) => Duration::from_secs(30),
        };
        let mut first = true;
        let mut identity = None;
        loop {
            let observation = match &mut self {
                Self::Ci(ci) => match ci.check("gh", first).await {
                    Ok(observation) => observation,
                    // Once it has worked, a failure of gh (the network, a rate limit) does not
                    // end a long wait: the timeout's answer says what went wrong last.
                    Err(error) if !first => {
                        Observation::Pending(json!({"error": format!("{error:#}")}))
                    }
                    Err(error) => return Err(error),
                },
                Self::Process(process) => process.check(&mut identity).await?,
                Self::File(log) => log.check().await?,
                Self::Http(endpoint) | Self::Package(endpoint) => endpoint.check().await?,
            };
            match observation {
                Observation::Pending(data) => wait.last.lock().expect("wait")[name] = data,
                Observation::Matched(data) => {
                    return Ok(json!({"state":"matched", "source":name, "data":data}));
                }
            }
            first = false;
            tokio::time::sleep(interval).await;
        }
    }
}

#[derive(Default)]
pub(crate) struct Waits(Mutex<Registry>);

#[derive(Default)]
struct Registry {
    waits: Vec<Arc<Wait>>,
    closing: bool,
}

impl Waits {
    fn kept(&self) -> MutexGuard<'_, Registry> {
        let mut kept = self.0.lock().expect("waits");
        let (mut count, mut bytes) = (0, 0);
        // As for scripts, keep live waits and the newest results within a budget.
        kept.waits.reverse();
        kept.waits.retain(|wait| {
            wait.end.borrow().as_ref().is_none_or(|end| {
                if end.at.elapsed() >= KEEP {
                    return false;
                }
                count += 1;
                bytes += end.answer.len();
                count <= 200 && bytes <= 64 << 20
            })
        });
        kept.waits.reverse();
        kept
    }

    pub fn find(&self, id: &str) -> Result<Arc<Wait>> {
        self.kept().waits.iter().find(|w| w.id == id.trim()).cloned()
            .with_context(|| format!("No wait `{id}`. See `running_prompts`. Results last up to a day or until server restart."))
    }

    pub fn describe(&self) -> Vec<Value> {
        self.kept().waits.iter().map(|w| w.describe()).collect()
    }

    pub fn shut_down(&self) {
        let mut kept = self.kept();
        kept.closing = true;
        for wait in &kept.waits {
            wait.cancel(Some("server"));
        }
    }

    pub fn open(
        &self,
        request: Request,
        client: Option<&str>,
        cwd: Option<&Path>,
        events: &Arc<Events>,
    ) -> Result<Arc<Wait>> {
        let Request {
            id,
            label,
            timeout,
            ci,
            process,
            file,
            http,
            package,
        } = request;
        if let Some(id) = id {
            ensure!(
                label.is_none()
                    && timeout.is_none()
                    && ci.is_none()
                    && process.is_none()
                    && file.is_none()
                    && http.is_none()
                    && package.is_none(),
                "Give `id` alone to join a wait."
            );
            return self.find(&id);
        }
        let ms = timeout.context("Give a `timeout` in milliseconds.")?;
        ensure!(ms > 0, "Give a positive timeout.");
        let duration = Duration::from_millis(ms);
        let since = Utc::now();
        let deadline = chrono::Duration::from_std(duration)
            .ok()
            .and_then(|d| since.checked_add_signed(d))
            .context("Timeout is too large.")?;
        let until = Instant::now()
            .checked_add(duration)
            .context("Timeout is too large.")?;
        let mut probes = Vec::new();
        let mut sources = json!({});
        if let Some(ci) = ci {
            ci.validate()?;
            sources["ci"] = json!(ci);
            probes.push(Probe::Ci(ci));
        }
        if let Some(process) = process {
            ensure!(process.pid > 0, "Give a positive PID.");
            sources["process"] = json!(process);
            probes.push(Probe::Process(process));
        }
        if let Some(file) = file {
            let log = local::Log::new(file, cwd)?;
            sources["file"] = log.summary();
            probes.push(Probe::File(log));
        }
        if let Some(http) = http {
            let endpoint = http.endpoint()?;
            sources["http"] = endpoint.summary();
            probes.push(Probe::Http(endpoint));
        }
        if let Some(package) = package {
            sources["package"] = json!(package);
            probes.push(Probe::Package(package.endpoint(package.registry.base())?));
        }
        ensure!(!probes.is_empty(), "Give at least one source.");
        let wait = Arc::new(Wait {
            id: format!("wait-{:016x}", RandomState::new().build_hasher().finish()),
            label,
            since: since.to_rfc3339_opts(SecondsFormat::Millis, true),
            deadline: deadline.to_rfc3339_opts(SecondsFormat::Millis, true),
            sources,
            client: client.map(str::to_owned),
            last: Mutex::new(json!({})),
            events: Arc::clone(events),
            end: watch::Sender::default(),
        });
        {
            let mut kept = self.kept();
            ensure!(!kept.closing, "The server is ending.");
            kept.waits.push(Arc::clone(&wait));
        }
        tokio::spawn(Arc::clone(&wait).run(probes, until));
        Ok(wait)
    }
}

pub struct Wait {
    id: String,
    label: Option<String>,
    since: String,
    deadline: String,
    sources: Value,
    client: Option<String>,
    last: Mutex<Value>,
    events: Arc<Events>,
    end: watch::Sender<Option<End>>,
}

struct End {
    at: Instant,
    answer: String,
    state: String,
    matched: Option<(String, Value)>,
}

impl Wait {
    pub fn id(&self) -> &str {
        &self.id
    }

    async fn run(self: Arc<Self>, probes: Vec<Probe>, until: Instant) {
        let mut running: FuturesUnordered<_> = probes.into_iter().map(|p| p.run(&self)).collect();
        let mut ended = self.end.subscribe();
        let answer = tokio::select! {
            biased;
            _ = ended.wait_for(Option::is_some) => return,
            () = tokio::time::sleep_until(until) => self.progress("timeout"),
            result = running.next() => match result.expect("at least one source") {
                Ok(data) => data,
                Err(error) => json!({"state":"error", "error":format!("{error:#}")}),
            }
        };
        self.finish(answer);
    }

    fn progress(&self, state: &str) -> Value {
        json!({"id":self.id, "since":self.since, "state":state,
            "deadline":self.deadline, "last":*self.last.lock().expect("wait")})
    }

    fn describe(&self) -> Value {
        let mut entry = self.progress("waiting");
        entry["client"] = json!(self.client);
        entry["label"] = json!(self.label);
        entry["sources"] = self.sources.clone();
        if let Some(end) = &*self.end.borrow() {
            entry["state"] = json!(end.state);
            if let Some((source, data)) = &end.matched {
                entry["last"][source] = data.clone();
            }
        }
        entry
    }

    pub(crate) fn cancel(&self, client: Option<&str>) -> bool {
        let mut answer = self.progress("cancelled");
        answer["by"] = json!(client.unwrap_or("unknown"));
        self.finish(answer)
    }

    // Only the winner of a concurrent cancellation, match or timeout sends the event.
    fn finish(&self, mut answer: Value) -> bool {
        answer["id"] = json!(self.id);
        answer["since"] = json!(self.since);
        let won = self.end.send_if_modified(|end| {
            if end.is_some() {
                return false;
            }
            *end = Some(End {
                at: Instant::now(),
                state: answer["state"].as_str().expect("wait state").to_owned(),
                answer: answer.to_string(),
                matched: answer["source"].as_str().map(|name| {
                    // The full line and check links belong to the result, not the listing.
                    let mut data = answer["data"].clone();
                    if let Some(fields) = data.as_object_mut() {
                        fields.remove("line");
                        fields.remove("checks");
                    }
                    (name.to_owned(), data)
                }),
            });
            true
        });
        if won {
            self.events.send(WAIT_ENDED, || {
                Map::from_iter([
                    ("id".into(), json!(self.id)),
                    ("label".into(), json!(self.label)),
                    ("answer".into(), answer),
                ])
            });
        }
        won
    }

    pub async fn result(&self) -> Result<String> {
        let mut listener = self.end.subscribe();
        let end = listener
            .wait_for(Option::is_some)
            .await
            .expect("wait sender");
        let end = end.as_ref().expect("finished");
        if end.state == "error" {
            bail!("{}", end.answer);
        }
        Ok(end.answer.clone())
    }

    pub async fn in_call(&self, limit: Duration) -> Result<String> {
        tokio::time::timeout(limit, self.result())
            .await
            .unwrap_or_else(|_| Ok(self.progress("still waiting").to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    async fn server(path: &'static str, status: u16, body: Value) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("GET {path} HTTP/1.1")
            );
            while lines
                .next_line()
                .await
                .unwrap()
                .is_some_and(|s| !s.is_empty())
            {}
            let response = format!(
                "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.to_string().len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        url
    }

    #[tokio::test]
    async fn the_three_registries_use_exact_versions() {
        for (registry, name, path, body) in [
            (
                "pypi",
                "test",
                "/test/1.0.0/json",
                json!({"info":{"version":"1.0.0"}}),
            ),
            (
                "crates",
                "test",
                "/test/1.0.0",
                json!({"version":{"num":"1.0.0"}}),
            ),
            (
                "npm",
                "@org/test",
                "/@org%2Ftest/1.0.0",
                json!({"version":"1.0.0"}),
            ),
        ] {
            let wanted = json!({"name":name,"version":"1.0.0","registry":registry});
            let package: web::Package = serde_json::from_value(wanted.clone()).unwrap();
            let base = server(path, 404, json!({})).await;
            let probe = package.endpoint(&base).unwrap();
            assert!(matches!(
                probe.check().await.unwrap(),
                Observation::Pending(_)
            ));
            let base = server(path, 200, body).await;
            let probe = package.endpoint(&base).unwrap();
            let Observation::Matched(data) = probe.check().await.unwrap() else {
                panic!()
            };
            assert_eq!(data, wanted);
        }
    }

    #[tokio::test]
    async fn any_http_status_or_only_the_one_requested() {
        let base = server("/", 503, Value::Null).await;
        let http: web::Http = serde_json::from_value(json!({"url":base})).unwrap();
        let probe = http.endpoint().unwrap();
        let Observation::Matched(data) = probe.check().await.unwrap() else {
            panic!()
        };
        assert_eq!(data["status"], 503);

        let base = server("/ready?key=secret", 503, Value::Null).await;
        let request = json!({"timeout":30000, "http":{"url":format!("{base}/ready?key=secret"), "status":200}});
        let waits = Waits::default();
        let events = Arc::default();
        let wait = waits
            .open(
                serde_json::from_value(request).unwrap(),
                None,
                None,
                &events,
            )
            .unwrap();
        let listed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let listed = waits.describe();
                if listed[0]["last"]["http"]["status"] == 503 {
                    break listed;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(listed[0]["sources"]["http"]["url"], format!("{base}/ready"));
        assert!(!json!(listed).to_string().contains("secret"));
        let early: Value =
            serde_json::from_str(&wait.in_call(Duration::from_millis(1)).await.unwrap()).unwrap();
        assert_eq!(early["state"], "still waiting");
        assert_eq!(early["last"]["http"]["status"], 503);
        let joined = waits.find(early["id"].as_str().unwrap()).unwrap();
        assert!(wait.cancel(Some("test")));
        assert_eq!(joined.result().await.unwrap(), wait.result().await.unwrap());
    }
}
