//! The tool for the conversations that coding agents keep on this computer. All of it is
//! tracestore's; here is what an agent asks for and gets.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use agentpool_core::services::agent::{AgentProfile, AgentProfileStore, AgentSource};
use anyhow::{Context as _, Result, anyhow, bail};
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, Zoned};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tracestore::sessions::{self, AgentSession, Filter, Match, Outputs, Stopped, StoreError};
use tracestore::{Agent, Jq, Limits, Store, Usage, stores};

pub(crate) const PAST_SESSIONS: &str = "past_sessions";

/// So many sessions are listed if the caller does not say, and so many go through a jq filter.
const LISTED: usize = 20;
const FILTERED: usize = 100;
/// Days of token usage without a `since`.
const USAGE_DAYS: i64 = 7;
/// After that there is what was found until then. Many clients wait for a minute at most.
const TIME: Duration = Duration::from_secs(30);
/// Then it is stopped from outside: the tokens can't be stopped on the way.
const TIME_AT_MOST: Duration = Duration::from_secs(50);
/// No more is shown once there are so many bytes of it.
const SHOWN_BYTES: usize = 40_000;
/// A title can be a whole prompt.
const TITLE: usize = 200;
/// So many of the errors are shown: a filter can fail in each session.
const ERRORS: usize = 5;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Claude,
    Codex,
    Antigravity,
    OpenCode,
    Zed,
}

impl From<Kind> for Agent {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Claude => Self::Claude,
            Kind::Codex => Self::Codex,
            Kind::Antigravity => Self::Antigravity,
            Kind::OpenCode => Self::OpenCode,
            Kind::Zed => Self::Zed,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Per {
    Hour,
    Day,
    Month,
    Total,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Past {
    /// Only sessions of these agents.
    #[serde(default)]
    agents: Vec<Kind>,
    /// Only the session with this ID. It can also be a subagent's.
    id: Option<String>,
    /// Only sessions started in this folder or one in it, as an absolute path.
    folder: Option<PathBuf>,
    /// Only sessions with this text, in any case, in the title or in what was said and thought.
    text: Option<String>,
    /// Look for the `text` in the names, arguments and results of tools, too.
    #[serde(default)]
    tools: bool,
    /// Also the sessions of subagents.
    #[serde(default)]
    subagents: bool,
    /// Only sessions active since then, with a `text` those that have it in a message since then:
    /// how long ago ("7d", "12h"), a date or an RFC 3339 time.
    since: Option<String>,
    /// The same for the end, a date with its whole day.
    until: Option<String>,
    /// A jq filter that is run on each session.
    jq: Option<String>,
    /// Instead of sessions: the tokens used by all of them, subagents included, summed up by
    /// agent, model and this time. Only with `agents`, `since` (7 days without it) and `until`,
    /// which count by whole hours.
    usage: Option<Per>,
    /// How many sessions are listed (20 without it) or go through the `jq` filter (100 without
    /// it), or how many rows of `usage` are shown.
    limit: Option<NonZeroUsize>,
    /// Go on after so many: the `next_offset` of an earlier result.
    #[serde(default)]
    offset: usize,
}

pub(crate) fn tool() -> Tool {
    Tool::new(
        PAST_SESSIONS,
        "Search and query the conversations that coding agents (Claude Code, Codex, Antigravity, \
         OpenCode, Zed) keep on this computer, whoever started them. The last active come first, your \
         own usually among them.\n\n\
         Without `jq`: a list with title, folder, times, messages and tokens, and where a session \
         has the `text`. With `jq`: the outputs of that filter for each session that has some. With \
         `usage`: tokens by agent, model and time.\n\n\
         The filter's input is a session: {agent, id, title, cwd, path, started_at: \
         \"2026-12-24T09:00:00Z\", updated_at, is_subagent, parent_id, message_count, usage: {input, \
         output, cache_read, cache_write}, messages: [{id, role: \"user\" | \"assistant\" | ..., \
         author: \"person\" | \"agent\" | \"program\", timestamp, model, usage, text: what was said \
         and thought, parts}]}. The parts: {type: \
         \"text\" | \"thinking\", text}, {type: \"content\", items: [{type: \"text\", text}]} (from \
         users), {type: \"tool_call\", id, name, args: {...}}, {type: \"tool_result\", call_id, name, \
         content: [{type: \"text\", text}], is_error}. In `items` and `content` there can also be \
         files: other types, without a `text`. `args` that are no JSON are a string. What isn't \
         known is left out.\n\n\
         Examples: `.messages[-1].text` with an `id`: how it ended. `.messages[] | select(.role == \
         \"user\" and .text != \"\") | .text[:300]`: what was asked, also by agents and with notices of \
         the program. `select(.author == \"person\")` instead: what the user typed, but only Claude \
         Code tells. `.messages[].parts[] | \
         select(.type == \"tool_call\" and .name == \"Bash\") | .args.command | \
         select(test(\"docker\"))`: commands of Claude Code. A `text` or `folder` next to it makes it \
         faster.\n\n\
         A session with `ask_agent` can go on: call the tool `ask_agent` with that and a `prompt`. \
         Without a `cwd` in it, the folder is gone: give another. Results are cut at 40 KB and 30 \
         seconds: `stopped` says so, `next_offset` is where to go on. A session that has too many \
         outputs by itself is `cut`: get the others with its `id` and a narrower filter.",
        schema_for_type::<Past>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

/// What [`work`] gets on stdin.
#[derive(Serialize, Deserialize)]
struct Order {
    profiles: PathBuf,
    request: Past,
}

/// Have `agentpool-mcp past` do it: that can be stopped at any time, gives back all of its memory,
/// which can be a gigabyte, and a jq filter that wants more than there is ends only that. Dropping
/// the future kills it.
pub(crate) async fn query(request: Past, profiles: &Path) -> Result<String> {
    let order = Order {
        profiles: profiles.to_owned(),
        request,
    };
    // An update can have replaced the file since. Linux still has the one that runs here.
    let program = if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe()?
    };
    let mut worker = Command::new(program)
        .arg("past")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start `agentpool-mcp past`")?;
    let mut stdin = worker.stdin.take().context("no stdin")?;
    stdin.write_all(&serde_json::to_vec(&order)?).await?;
    drop(stdin);
    let output = tokio::time::timeout(TIME_AT_MOST, worker.wait_with_output()).await;
    let output = output.map_err(|_| {
        let seconds = TIME_AT_MOST.as_secs();
        anyhow!("It took more than {seconds} seconds. Ask for less, e.g. with a later `since`.")
    })??;
    let text = String::from_utf8(output.stdout)?;
    if output.status.success() {
        return Ok(text);
    }
    if text.is_empty() {
        bail!(
            "It ended early ({}), maybe for want of memory.",
            output.status
        );
    }
    bail!(text)
}

/// `agentpool-mcp past`: one call of the tool, from stdin to stdout.
pub fn work() -> Result<()> {
    let Order { profiles, request } = serde_json::from_reader(std::io::stdin().lock())?;
    let profiles = AgentProfileStore::load_from(profiles);
    let profiles: Vec<AgentProfile> = profiles.enabled().cloned().collect();
    let (text, is_error) = match run(&request, &profiles) {
        Ok(text) => (text, false),
        Err(error) => (format!("{error:#}"), true),
    };
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    if is_error {
        std::process::exit(1);
    }
    Ok(())
}

fn run(request: &Past, profiles: &[AgentProfile]) -> Result<String> {
    let now = Zoned::now();
    let agents: Vec<Agent> = request.agents.iter().map(|kind| (*kind).into()).collect();
    let mut stores = stores();
    stores.retain(|store| agents.is_empty() || agents.contains(&store.agent));
    let time = |name, text: &Option<String>, is_end| {
        let time = text.as_deref().map(|text| time(text, &now, is_end));
        time.transpose().with_context(|| format!("`{name}`"))
    };
    let since = time("since", &request.since, false)?;
    let until = time("until", &request.until, true)?;
    if let Some(per) = request.usage {
        let shown = usage(request, per, &stores, since, until, &now)?;
        return Ok(serde_json::to_string(&shown)?);
    }
    if let Some(folder) = &request.folder
        && !folder.is_absolute()
    {
        bail!("`folder` has to be an absolute path.");
    }
    if request.tools && request.text.is_none() {
        bail!("`tools` says where to look for a `text`, and there is none.");
    }
    let limit = request.limit.map(NonZeroUsize::get);
    let filter = Filter {
        ids: request.id.iter().cloned().collect(),
        folder: request.folder.clone(),
        since,
        until,
        text: request.text.clone(),
        tools: request.tools,
        subagents: request.subagents,
        offset: request.offset,
        limit: limit.or(Some(match request.jq {
            Some(_) => FILTERED,
            None => LISTED,
        })),
        count: false,
        timeout: Some(TIME),
        ..Filter::default()
    };
    let shown = match &request.jq {
        Some(jq) => filtered(jq, &stores, &filter, profiles),
        None => listed(&stores, &filter, profiles),
    };
    Ok(serde_json::to_string(&shown?)?)
}

/// What a result shows, one entry after the other as far as they fit.
#[derive(Default)]
struct Page {
    entries: Vec<Box<RawValue>>,
    bytes: usize,
}

impl Page {
    /// `false` if it does not fit any more. The first one always does.
    fn add(&mut self, entry: &impl Serialize) -> Result<bool> {
        let entry = to_raw_value(entry)?;
        self.bytes += entry.get().len();
        let fits = self.entries.is_empty() || self.bytes <= SHOWN_BYTES;
        if fits {
            self.entries.push(entry);
        }
        Ok(fits)
    }
}

/// Why a result ends before all is told, and where to go on.
#[derive(Default, Serialize)]
struct End {
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
}

impl End {
    fn new(why: Stopped, next_offset: Option<usize>) -> Self {
        Self {
            stopped: Some(why.as_str()),
            next_offset,
        }
    }
}

#[derive(Serialize)]
struct Shown {
    #[serde(skip_serializing_if = "Option::is_none")]
    sessions: Option<Vec<Box<RawValue>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Vec<Box<RawValue>>>,
    #[serde(flatten)]
    end: End,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<StoreError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    more_errors: Option<usize>,
}

impl Shown {
    fn new(end: End, mut errors: Vec<StoreError>) -> Self {
        let more_errors = errors.len().checked_sub(ERRORS).filter(|more| *more > 0);
        errors.truncate(ERRORS);
        Self {
            sessions: None,
            since: None,
            usage: None,
            end,
            errors,
            more_errors,
        }
    }

    fn sessions(page: Page, end: End, errors: Vec<StoreError>) -> Self {
        Self {
            sessions: Some(page.entries),
            ..Self::new(end, errors)
        }
    }
}

/// A session with the names that a jq filter sees.
#[derive(Serialize)]
struct Entry<'a> {
    agent: Agent,
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_subagent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Usage>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    matches: &'a [Match],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    outputs: &'a [Box<RawValue>],
    /// Its outputs may not be all.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cut: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ask_agent: Option<GoOn<'a>>,
}

impl<'a> Entry<'a> {
    fn new(session: &'a AgentSession, profiles: &'a [AgentProfile]) -> Self {
        let title = session.title.as_deref().map(|title| {
            let end = title.char_indices().nth(TITLE);
            end.map_or(Cow::Borrowed(title), |(end, _)| {
                format!("{}…", &title[..end]).into()
            })
        });
        Self {
            agent: session.agent,
            id: &session.id,
            title,
            cwd: session.cwd.as_deref(),
            started_at: session.started_at.map(seconds),
            updated_at: session.updated_at.map(seconds),
            is_subagent: session.is_subagent,
            parent_id: session.parent_id.as_deref(),
            message_count: session.message_count,
            usage: None,
            matches: &session.matches,
            outputs: &[],
            cut: false,
            ask_agent: GoOn::with(session, profiles),
        }
    }
}

fn seconds(time: Timestamp) -> Timestamp {
    Timestamp::from_second(time.as_second()).unwrap_or(time)
}

/// What `ask_agent` takes to go on in a session.
#[derive(Serialize)]
struct GoOn<'a> {
    agent: &'a str,
    session: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
}

impl<'a> GoOn<'a> {
    /// `None` if no agent takes it. A subagent's session is its parent's. Claude Code and Codex go on
    /// in any folder if that of the session is gone (tried in December 2026). `OpenCode` only opens
    /// a session in its own, and of Antigravity it isn't known.
    fn with(session: &'a AgentSession, profiles: &'a [AgentProfile]) -> Option<Self> {
        let path = session.path.as_deref()?;
        let is_archived = path.components().any(|it| it.as_os_str() == ARCHIVED);
        if session.is_subagent || (session.agent == Agent::Codex && is_archived) {
            return None;
        }
        let cwd = session.cwd.as_deref().filter(|cwd| Path::new(cwd).is_dir());
        if cwd.is_none() && !matches!(session.agent, Agent::Claude | Agent::Codex) {
            return None;
        }
        let mut profiles = profiles.iter();
        let profile = profiles.find(|profile| agent_of(profile) == Some(session.agent))?;
        Some(Self {
            agent: &profile.id,
            session: &session.id,
            cwd,
        })
    }
}

/// Codex moves archived sessions there and does not open them.
const ARCHIVED: &str = "archived_sessions";

/// The agent whose sessions a profile can open: known by how it is started, as its ID and name are
/// the user's. `None` also if it keeps them elsewhere than those read here.
fn agent_of(profile: &AgentProfile) -> Option<Agent> {
    let (words, env) = match &profile.source {
        AgentSource::Registry {
            registry_id, env, ..
        } => (vec![Cow::Borrowed(registry_id.as_str())], env),
        AgentSource::Custom { command, args, env } => {
            let args = args.iter().map(|arg| arg.as_str().into());
            (
                std::iter::once(command.to_string_lossy())
                    .chain(args)
                    .collect(),
                env,
            )
        }
        AgentSource::Remote { .. } => return None,
    };
    // Also in a path, as `node .../claude-agent-acp/dist/index.js`
    let parts = words
        .iter()
        .flat_map(|word| word.split(['/', '\\', '@', ' ']));
    let agent = parts.into_iter().find_map(|part| {
        let starts = |names: &[&str]| names.iter().any(|name| part.starts_with(name));
        match part.split('.').next()? {
            "agy" => Some(Agent::Antigravity),
            "opencode" => Some(Agent::OpenCode),
            _ if starts(&["claude-agent-acp", "claude-code-acp", "claude-acp"]) => {
                Some(Agent::Claude)
            }
            _ if starts(&["codex-acp"]) => Some(Agent::Codex),
            _ if starts(&["antigravity-acp"]) => Some(Agent::Antigravity),
            _ => None,
        }
    })?;
    let moved_by: &[&str] = match agent {
        Agent::Claude => &["CLAUDE_CONFIG_DIR"],
        Agent::Codex => &["CODEX_HOME"],
        Agent::OpenCode => &["XDG_DATA_HOME", "OPENCODE_DB"],
        Agent::Antigravity | Agent::Zed => &[],
    };
    let is_elsewhere = moved_by.iter().any(|name| {
        let own = env.get(*name).filter(|value| !value.is_empty());
        own.is_some_and(|own| std::env::var_os(name).is_none_or(|ours| ours != own.as_str()))
    });
    (!is_elsewhere).then_some(agent)
}

/// The sessions themselves, without those of their text.
fn listed(stores: &[Store], filter: &Filter, profiles: &[AgentProfile]) -> Result<Shown> {
    let start = Instant::now();
    let found = sessions::find(stores, filter);
    let mut page = Page::default();
    for (index, session) in found.results.iter().enumerate() {
        let mut entry = Entry::new(session, profiles);
        // The rest of the list is still good without it
        if start.elapsed() < TIME
            && let Ok(read) = sessions::read(session)
        {
            entry.message_count = Some(read.messages.len() as u64);
            entry.usage = Some(read.usage);
        }
        if !page.add(&entry)? {
            let end = End::new(Stopped::Size, Some(filter.offset + index));
            return Ok(Shown::sessions(page, end, found.errors));
        }
    }
    let next = Some(filter.offset + found.results.len());
    let next = next.filter(|next| *next > filter.offset);
    let end = found.stopped.map(|why| End::new(why, next));
    Ok(Shown::sessions(page, end.unwrap_or_default(), found.errors))
}

/// The outputs of a jq filter for each session.
fn filtered(
    code: &str,
    stores: &[Store],
    filter: &Filter,
    profiles: &[AgentProfile],
) -> Result<Shown> {
    let compiled = |code: &str| Jq::new(code).map_err(|error| anyhow!("`jq`: {error}"));
    // So that an error tells the right place
    compiled(code)?;
    // tracestore leaves out sessions without an output. With one more for each, it is known how
    // many were looked at, and so where to go on.
    let jq = compiled(&format!("0, (\n{code}\n)"))?;
    let limit = filter.limit.unwrap_or(FILTERED);
    let limits = Limits {
        outputs: SHOWN_BYTES.saturating_add(limit),
        bytes: SHOWN_BYTES.saturating_add(limit),
    };
    let found = sessions::query(stores, &jq, filter, &limits);
    let mut page = Page::default();
    let looked_at = found.results.len();
    for (index, Outputs { session, values }) in found.results.iter().enumerate() {
        let outputs = values.get(1..).unwrap_or_default();
        // Its outputs may not be all: it comes whole with the next page, unless it is alone here
        let is_cut = index + 1 == looked_at
            && matches!(found.stopped, Some(Stopped::Size | Stopped::Timeout));
        let entry = Entry {
            started_at: None,
            message_count: None,
            outputs,
            cut: is_cut,
            ..Entry::new(session, profiles)
        };
        let is_first = page.entries.is_empty();
        if (is_cut && !is_first) || ((is_cut || !outputs.is_empty()) && !page.add(&entry)?) {
            let why = found.stopped.filter(|_| is_cut).unwrap_or(Stopped::Size);
            let end = End::new(why, Some(filter.offset + index));
            return Ok(Shown::sessions(page, end, found.errors));
        }
    }
    // One that can't be read is not counted: some come twice then, but none is missed
    let end = found.stopped.map(|why| {
        let next = match why {
            Stopped::Limit => limit,
            _ => looked_at,
        };
        End::new(why, (next > 0).then_some(filter.offset + next))
    });
    Ok(Shown::sessions(page, end.unwrap_or_default(), found.errors))
}

/// Tokens in the user's time zone.
#[derive(Serialize)]
struct Row<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<&'a str>,
    agent: Agent,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    /// Zed doesn't tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    responses: Option<u64>,
    #[serde(flatten)]
    usage: Usage,
}

fn usage(
    request: &Past,
    per: Per,
    stores: &[Store],
    since: Option<Timestamp>,
    until: Option<Timestamp>,
    now: &Zoned,
) -> Result<Shown> {
    if request.id.is_some()
        || request.folder.is_some()
        || request.text.is_some()
        || request.jq.is_some()
        || request.subagents
        || request.tools
    {
        bail!(
            "`usage` is of all sessions: next to it there can only be `agents`, `since`, `until`, \
             `limit` and `offset`. The tokens of some sessions are in their `.usage` for `jq`."
        );
    }
    let since = match since {
        Some(since) => since,
        None => now.checked_sub(Span::new().days(USAGE_DAYS))?.timestamp(),
    };
    let format = match per {
        Per::Hour => Some("%Y-%m-%dT%H"),
        Per::Day => Some("%Y-%m-%d"),
        Per::Month => Some("%Y-%m"),
        Per::Total => None,
    };
    let found = sessions::usage(stores, since);
    let mut sums: BTreeMap<_, (u64, Usage)> = BTreeMap::new();
    for row in &found.results {
        // In UTC, and all there is to know: in a time zone with half hours, some are in the next day
        let hour: Timestamp = format!("{}:00Z", row.hour).parse()?;
        if until.is_some_and(|until| hour >= until) {
            continue;
        }
        let hour = hour.to_zoned(now.time_zone().clone());
        let time = format.map(|format| hour.strftime(format).to_string());
        let key = (Reverse(time), row.agent, &row.model);
        let sum = sums.entry(key).or_default();
        sum.0 += row.responses;
        sum.1 += row.usage;
    }
    let mut page = Page::default();
    let mut end = End::default();
    let limit = request.limit.map_or(usize::MAX, NonZeroUsize::get);
    for (index, ((time, agent, model), (responses, usage))) in
        sums.iter().skip(request.offset).enumerate()
    {
        let row = Row {
            time: time.0.as_deref(),
            agent: *agent,
            model: model.as_deref(),
            responses: Some(*responses).filter(|count| *count > 0),
            usage: *usage,
        };
        let next = Some(request.offset + index);
        if index == limit {
            end = End::new(Stopped::Limit, next);
            break;
        }
        if !page.add(&row)? {
            end = End::new(Stopped::Size, next);
            break;
        }
    }
    Ok(Shown {
        since: Some(seconds(since)),
        usage: Some(page.entries),
        ..Shown::new(end, found.errors)
    })
}

/// A time as a caller writes it. A date is its start, or as an end the start of the next day.
fn time(text: &str, now: &Zoned, is_end: bool) -> Result<Timestamp> {
    let text = text.trim();
    let zone: &TimeZone = now.time_zone();
    if let Ok(time) = text.parse::<Timestamp>() {
        return Ok(time);
    }
    if text.len() == "2026-12-24".len()
        && let Ok(date) = text.parse::<Date>()
    {
        let date = if is_end { date.tomorrow()? } else { date };
        return Ok(date.to_zoned(zone.clone())?.timestamp());
    }
    if let Ok(time) = text.parse::<DateTime>() {
        return Ok(time.to_zoned(zone.clone())?.timestamp());
    }
    let Ok(ago) = text.parse::<Span>() else {
        bail!("`{text}` is not like \"7d\", \"2026-12-24\" or \"2026-12-24T09:00:00Z\"");
    };
    // "7d ago" is negative
    Ok(now.checked_sub(ago.abs())?.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_as_callers_write_them() {
        let now: Zoned = "2026-12-24T09:30:00+01:00[Europe/Berlin]".parse().unwrap();
        let at = |text: &str, is_end| time(text, &now, is_end).map(|time| time.to_string());
        for (text, start, end) in [
            ("7d", "2026-12-17T08:30:00Z", None),
            ("12 hours ago", "2026-12-23T20:30:00Z", None),
            (
                "2026-12-20",
                "2026-12-19T23:00:00Z",
                Some("2026-12-20T23:00:00Z"),
            ),
            ("2026-12-20T10:00", "2026-12-20T09:00:00Z", None),
            ("2026-12-20T10:00:00Z", "2026-12-20T10:00:00Z", None),
        ] {
            assert_eq!(at(text, false).unwrap(), start, "{text}");
            assert_eq!(at(text, true).unwrap(), end.unwrap_or(start), "{text}");
        }
        assert!(at("yesterday", false).is_err());
    }

    #[test]
    fn agents_are_known_by_how_they_are_started() {
        let custom = |command: &str, args: &[&str], env: &[(&str, &str)]| {
            let args = args.iter().map(|arg| (*arg).to_owned()).collect();
            let env = env
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into()));
            agent_of(&AgentProfile::custom(
                "x",
                "X",
                command,
                args,
                env.collect(),
            ))
        };
        let registry = |id: &str| agent_of(&AgentProfile::registry("x", "X", id, BTreeMap::new()));
        let claude = Some(Agent::Claude);
        assert_eq!(registry("claude-acp"), claude);
        assert_eq!(registry("codex-acp"), Some(Agent::Codex));
        assert_eq!(registry("opencode"), Some(Agent::OpenCode));
        assert_eq!(registry("gemini"), None);
        let package = "@agentclientprotocol/claude-agent-acp@0.70.0";
        assert_eq!(custom("npx", &["-y", package], &[]), claude);
        let script = "/opt/claude-agent-acp/dist/index.js";
        assert_eq!(custom("node", &[script], &[]), claude);
        assert_eq!(
            custom("/usr/bin/agy", &["acp"], &[]),
            Some(Agent::Antigravity)
        );
        assert_eq!(
            custom(r"C:\bin\opencode.exe", &["acp"], &[]),
            Some(Agent::OpenCode)
        );
        assert_eq!(custom("my-agent", &["acp"], &[]), None);
        // Its sessions are not those read here
        let env = [("CLAUDE_CONFIG_DIR", "/nowhere/else")];
        assert_eq!(custom("claude-agent-acp", &[], &env), None);
        let remote = AgentProfile::remote("x", "X", "wss://claude-acp", None, BTreeMap::new());
        assert_eq!(agent_of(&remote), None);
    }
}
