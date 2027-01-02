# agentpool-mcp

An MCP server that lets one coding agent ask others: Claude Code asks Codex for a review, or the
other way round. The others run over [ACP](https://agentclientprotocol.com) (v2 or v1), in the
profiles of the agentpool-rs app.

| Tool | |
|---|---|
| `agent_info` | the agents, with their models, modes and other session options, the kinds of content they take, and the remaining quota where an agent tells it |
| `ask_agent` | runs your [prompt programs](https://phil65.github.io/agentpool-rs/scripts/#prompt-programs), then asks an agent and returns its answer and session ID |
| `set_session` | renames or deletes an agent's session |
| `mcp_servers` | [named MCP servers](#named-mcp-servers) for agents and scripts, their settings, missing keys and tools |
| `set_mcp_server` | adds, replaces or removes a named MCP server |
| `decision_models` | lists [decision models](#decision-models) and what they accept |
| `decide` | asks a [decision model](#decision-models) to classify, route or extract data |
| `scripts` | lists [saved programs](#saved-programs), their paths, triggers, active queue policy, default queue source and what can be set |
| `run_script` | runs a [program](#scripts) on the server that prompts agents, waits for events and decides. [Run folders](https://phil65.github.io/agentpool-rs/scripts/#run-folders) give scripts `folder({from})`, `dir.keep()` and `dir.restore(id)` |
| `script_trace` | follows a script’s calls, visits and `show` updates or reads them after it ends |
| `wait_for` | [waits on the server](https://phil65.github.io/agentpool-rs/tools/#waiting-for-a-result) for CI, a process to exit, a file or log line, an HTTP response or a package version. Give a timeout in milliseconds or join by ID |
| `running_prompts` | the prompts that agents work on or have queued right now, with [what they have used](#what-a-prompt-has-used), any `queue_error`, the agents that have a process, scripts and waits |
| `session_activity` | [what an agent is doing](#session-activity) in a session, or what it did in its last prompt |
| `cancel_prompt` | cancels a prompt, script or wait, marked as destructive |
| `acp_log` | reads the [ACP messages](#acp-messages) exchanged with one agent |
| `acp_send` | sends a request or notification for [debugging](#acp-messages), marked as destructive |
| `past_sessions` | searches and queries the [conversations](#past-sessions) that agents have had on this computer |
| `set_agent_enabled` | turns an agent on or off, marked as destructive |
| `hooks` | the [hooks](#hooks), with what is wrong with them and what came of the last runs |
| `set_hook` | adds, replaces or removes a hook, marked as destructive |
| `try_hook` | shows what a hook's filters do with a message or the last messages of an agent |

There are no roles and no built-in prompts: the caller writes the prompt.

- **In the background.** For clients with MCP tasks (Claude Code 2.1.304 or later) `ask_agent`
  returns at once, and the client gets the answer when it is there. Other clients wait for it.
- **Files.** `files` attaches images, audio and short texts as the agent accepts them (up to 10 MB,
  20 MB and 256 KB), and everything else as a link, which a remote agent can't open.
- **A worktree of its own.** With `worktree`, the agent works in a new git worktree, and the answer
  tells what it has changed. See [below](#worktrees).
- **Data instead of text.** With a `schema`, the answer matches that JSON Schema. See
  [below](#answers-after-a-schema).
- **Pictures and sound** that an agent puts into its answer come after the text, and those that its tools
  return as files. See [below](#pictures-and-sound).
- **Follow-ups.** Pass the `session` of an answer back to go on in the same context, also after a
  restart if the agent stores its sessions.
- **Titles and deletion.** Give `ask_agent` a `title` for a new session or a follow-up. If the title
  cannot be set, the prompt still runs and the answer says why (`title_error` in a script).
  To rename without a prompt, call `set_session` with
  `{"agent":"codex","session":"01a2b3","title":"Parser review"}`. Give `"remove":true` instead
  of `title` to delete it at the agent and forget its replay here. Wait for any prompt to end
  or use `cancel_prompt` first. Both operations take IDs from `past_sessions` too.
  Check `title` and `delete` in `agent_info` for support.
- **Forks.** If `agent_info` says `"fork": true`, pass the old ID as `fork` instead of `session`.
  For example, `{"agent":"codex","cwd":"/repo","fork":"01a2b3","prompt":"Check the parser."}`
  asks in a new session with that history. Use the new ID for follow-ups. Fork the original again
  for a different question. Files in the same folder are still shared. For an earlier point, add
  `fork_cursor` with a `cursorId` the agent marked for forking in the open source session.
- **Session setup.** Give the agent extra instructions, folders and [named MCP servers](#session-setup)
  when opening a session.
- **Something to say while it works.** With `delivery`, a prompt also gets to a session that is busy. See
  [below](#steer-and-queue).
- **Permissions and questions** of the agent go to the client's user as elicitations, one per
  request. A client that can't ask anyone refuses them. In Claude Code, an `Elicitation` hook can
  answer instead of the user. If you don't want to be asked, let an agent [do what it wants](#permissions).
- **Everything about one agent.** `agent_info` with an `agent` adds that agent's whole answer to
  ACP's `initialize`: version, logins, capabilities and `_meta`. An ACP v1 agent's is shown in the
  form of v2.
- **Models.** With an `agent` or a `search`, each model has the content it accepts, its context, API
  prices, knowledge cutoff and release date, its benchmark scores and how fast it is. Up to 10
  models of an agent are shown with all their scores, more only with the main ones. `search` also finds the
  content: "gemini video".
- **Long lists** come in pages of 50 values (`page`), and `search` finds values by words of their
  ID, name or description, in one agent or in all: opencode alone has more than a thousand models.
  Each option says `of` how many values. If none match, lists of up to 10 values stay whole
  on the first page, so you can still see modes and effort levels. Across all agents, those
  with no matches are only named in `no_match`. With an `agent`, `initialize` stays visible
  with `search` and on every page. Past the last page the agent says how many `pages` it has.
- **By stats instead of by name.** Both tools take a `pick`: `ask_agent` asks the best model that
  meets it, or several at once, and `agent_info` lists the best ones (5, or `limit`). See
  [below](#pick).
- **Options** (`{"model": "...", "mode": "..."}`) are set before the prompt. If one can't be set,
  the prompt isn't sent.
- **Settings of the agent's own.** `meta` is sent as it is, as `_meta` of the request that opens the
  session. What an agent takes there, only its own docs say, and it ignores the rest. Claude Code takes the
  options of its Agent SDK: `{"claudeCode": {"options": {"disallowedTools": ["Bash"]}}}`.

## Session setup

`ask_agent` and a script's `ask()` take three more settings when they open a session. For example,

```json
{
  "agent": "codex", "cwd": "/repo", "prompt": "Check the parser against the spec.",
  "system_prompt": "Quote the section you rely on.",
  "directories": ["/specs"], "mcp_servers": ["docs"]
}
```

- `system_prompt` appends text to the agent's own instructions. `directories` adds folders besides
  `cwd`, each an absolute path. `mcp_servers` takes names only. A `schema` still gets its answer tool.
- `agent_info` says whether the agent takes `system_prompt` and `directories`. Under `mcp_servers`
  it says which of `stdio`, `http` and `acp` it takes. A remote agent can't start a local stdio server.
- Give these settings on a new session, a `fork` or the first time this server opens a `session`,
  for example one from `past_sessions`. Leave them out on follow-ups and with `delivery: "steer"`.
  Even after the agent goes idle, the server remembers the setup and looks up the names again
  when it reopens the session. Use `fork` for a different setup.

### Named MCP servers

`mcp_servers` lists both files beside `agents.json`. Each entry gives its `source`.
A name in `mcp_servers.json` wins over the same name in the app's `settings.json`. The latter
then has `"shadowed": true`. You can name an app server even if it is turned off there.

Before writing a [script](#mcp-servers-in-scripts), look up a server's tools with `mcp_servers`.
Each lookup starts a separate connection and closes it when done. Give an absolute `cwd` to
choose its working folder and MCP root.

- `{"tools":"camera"}` gives up to 40 names with the first line of each description
  (up to 140 characters). If there is a `next`, pass it back as `offset`.
- `{"tools":"camera","tool":"take_picture"}` gives that tool's full `description` and `inputSchema`.

`set_mcp_server` takes the whole config on each change. For stdio give a command and optionally
arguments and environment variables. For HTTP give a URL and optionally headers.

```json
{"name":"docs","command":"docs-mcp","args":["serve"],"env":{"LANG":"en"},"secrets":["GITHUB_TOKEN"]}
```

```json
{"name":"reference","url":"https://docs.example/mcp","headers":{"Accept-Language":"en"},"secrets":["Authorization"]}
```

`{"name":"docs","remove":true}` removes the entry from `mcp_servers.json`. That is the only file
this tool writes. The app's entry, if any, takes effect again. Removing a server leaves its keys
in the keyring, as the app may use them too.

### Keys

Never put API keys or tokens in a config. Give the names of environment variables or headers
in `secrets` and tell the user which `missing` keys to set. A prompt that needs a missing key fails.
If a value comes in under a name like `GITHUB_TOKEN` or `Authorization`, the server puts it in the
system keyring and keeps only the name in the file. If the keyring refuses it, the config isn't saved.
The agent and live [hooks](#hooks) get the real values. The server remembers values it reads from
the keyring for an agent or MCP server until the server exits. It replaces matches with `[keyring]` in tool output,
including [ACP messages](#acp-messages), and before scripts and `try_hook` see them. This covers
literal values, including inside longer strings. Other secrets and transformed values can still show up.

The app's **Session Context & MCP Servers** dialog saves keys from registry entries in the same
keyring accounts. Use the same server name and environment variable or header name. The manual
**Add MCP Server** form has no fields for these values. On Linux with Secret Service, the user
can run the following command and enter the value at the prompt.

```sh
secret-tool store --label='docs GITHUB_TOKEN' service agentpool-rs username mcp/docs/env/GITHUB_TOKEN
```

For an HTTP header use e.g. `mcp/reference/header/Authorization` as the username and enter the full
header value, including `Bearer ` if needed.

## Permissions

An agent with `"permissions": "allow"` in [`agents.json`](#agents) gets every permission it asks for, and you are not asked:

```json
{"id": "gemini", "name": "Gemini", "permissions": "allow",
 "source": {"type": "custom", "command": "agy", "args": ["acp"]}}
```

**It then does all that your account may, outside of its folder too.** A [`worktree`](#worktrees) keeps your
repository clean, but it is no sandbox. Only a sandbox of the agent's own, such as that of Codex, still holds, until the agent
asks to leave it.

- Without it, or with anything but `allow`, you are asked. A change counts from the next request on, also in a turn that runs. If
  you change its name or how it is started, it has to start again first.
- It holds for the agent's subagents too, and in the [app](https://phil65.github.io/agentpool-rs/agents/).
- **Questions still go to you**: forms, links, and requests that are a choice rather than a yes or no. These are the ones about a
  change of the agent's mode, such as to approve a plan, those with several ways to allow it once, and those that can't be refused.
- **So does what is not clear**: a request outside of a turn, such as from something that goes on in the background after it, in a
  turn that was cancelled, of a subagent that the agent has not told of in this turn, or about a tool call whose kind it doesn't say.
  All of that has to hold still when the answer is given.
- The request is allowed once. Only if the agent has nothing but an option for always, that is taken.
- **"All but this" is a [hook](#hooks)**, as they come first. What one refuses stays refused:

  ```json
  [{
    "id": "no-push",
    "when": ".message.method == \"session/request_permission\" and (.tool.rawInput | tostring | test(\"git push|sudo\"))",
    "run": "echo 'Leave that to the user.' >&2; exit 2",
    "wait": true
  }]
  ```

  It is no wall, as it only knows the words. If a hook fails on a request, takes too long or can't be used because something is wrong
  with it, you are asked.
- **For one prompt**, `"permissions": "ask"` has you asked all the same. If it comes into a running turn (`delivery: "steer"`), that
  goes for the rest of the turn. The other way round is refused: only you can allow it, in the file.
- An answer says how many requests were allowed, and so do `running_prompts` and scripts (`permissions_allowed`).
  `past_sessions` has the commands. `agent_info` tells the `permissions` of each agent.

```text
session: 01a2b3
permissions allowed: 16 (by the agent's setting, nobody was asked)
```

`ask` keeps you in the loop, it doesn't lock out the model that calls these tools: that can also choose a freer `mode`
for the agent, answer with `onQuestion` in a script, or set a hook that allows. Your client asks you before it calls a tool, if you want that.

## Pick

"The best coding model that is not from Anthropic, with at least 20 % of its quota left":

```json
{"pick": {"best": "coding_agent", "min": {"quota": 20}, "not_vendor": ["anthropic"]}, "prompt": "...", "cwd": "/..."}
```

| Field | |
|---|---|
| `best` | The highest value wins. Use an Artificial Analysis index (`coding_agent`, `intelligence`), a Design Arena category (`website`, `dataviz`), `speed` or `price`. Prefix the name with `-` for the lowest value. |
| `min` | inclusive lower limits by the same names, plus `quota` (percent left) |
| `max` | inclusive upper limits by measure, e.g. `{"price": 5}` |
| `all_values` | include every known measure and its source. Defaults to `false`. |
| `not_vendor` | makers whose models are out, as in OpenRouter's IDs |
| `accepts` | content the model has to take: `text`, `image`, `audio`, `video`, `pdf` |
| `agents`, `not_agents` | only these agents, or all but these. Without them all count, also remote ones |
| `count` | ask so many at once, see [below](#several-at-once) |
| `same_vendor` | with `count`: also several models of one maker |

Give `agent_info` just `{"measures": true}` (in a script, `await agents({measures: true})`) to get the sorted
`measures` for `best`, `min` and `max`, plus `min_only: ["quota"]`, without starting agents or asking for quota.

For the cheapest model with a coding score of at least 50, up to $5 per million tokens, use
`{"pick": {"best": "-price", "min": {"coding_agent": 50}, "max": {"price": 5}}}`.
`price` averages the base input and output API prices from models.dev in USD per million tokens,
assuming equal amounts of each and ignoring caching and long-context tiers.

By default, `values` and the sources cover only the measures used by `best`, `min` and `max`.
For all known measures in the model list, a script’s `ask` result or a structured `ask_agent` answer,
set `all_values` in the pick, e.g. `await agents({pick: {best: "coding_agent", all_values: true}})`.

The `picked:` line always shows only the measures that counted.

```text
session: 01a2b3
picked: codex with the model gpt-6.3-astra (coding_agent 55, quota 64 % left)
left out: opencode (tells no quota)
Indexes: Artificial Analysis (https://artificialanalysis.ai) via OpenRouter; small differences mean little.
```

- A name that does not exist is an error that lists those that do. If no model is left, nobody is
  asked, and the error says why for each agent.
- A model without the value asked for can't win or pass a limit.
- Of equal models, that of a local agent goes before a remote one, then the one with more quota
  left, then the order of `agents.json`. If an agent has a model under several values, its default
  is taken, or else the first.
- A category that both arenas of Design Arena have needs its arena: `models/3d` or `agents/3d`.
- Only a pick with `min.quota` asks for fresh quota. Otherwise a cached value can still break ties
  and appears only with `all_values`, marked `quota_is_old`. The lowest of the plan's windows counts. A pool named after a
  model ("Opus weekly") counts only for that model, and credits or extra usage only if there is no
  plan.
- `options` still apply, except for the model.
- If the picked agent fails, the best model of the next agent gets the prompt, and the answer says who has
  `failed before` and why. That needs a clean start: if the agent has done more than read, nobody goes on in the
  same folder, only with a `worktree`, as the next one gets its own. Nor does anyone after a `cancel_prompt` or
  with a `count`.
- A remote agent can't see `cwd` or files of this machine. Leave it out with `not_agents` if that
  matters.

### Several at once

With a `count` the prompt goes to the best models at the same time, each from another maker:

```json
{"pick": {"best": "coding_agent", "count": 2}, "prompt": "...", "cwd": "/..."}
```

The result has a text for each answer, best model first, and one about them all:

```text
1. codex with the model gpt-6.3-astra (coding_agent 55)
session: 01a2b3

The lock is held across the `await` in ...
```

```text
2. gemini with the model gemini-4.1-pro (coding_agent 52) failed
session: 7f3c

out of quota
```

- It is only an error if all fail.
- If fewer meet the `pick`, those are asked, and the last text says so.
- With a `worktree` each has its own. With a `schema` the `structuredContent` is
  `{"answers": [{"agent": "codex", "model": "...", "answer": ..., "session": "01a2b3"}, ...], "about": "..."}`,
  and one that failed has an `error` in place of the `answer`.
- `running_prompts` lists each by itself, and `cancel_prompt` ends one of them. Cancelling the task ends all.
- No model is asked twice, even if several agents have it. `agent_info` with the same `pick` lists who
  would be asked.

## Answers after a schema

```json
{"agent": "codex", "prompt": "Which functions of src/parser.rs lack tests?", "cwd": "/home/me/project",
 "schema": {"type": "array", "items": {"type": "string"}}}
```

The result has the data in its `structuredContent`, with what else there is to say, and as text:

```json
{"answer": ["parse_header", "skip_comment"], "session": "01a2b3"}
```

- The agent gets an MCP tool for its answer, whose input is what the schema describes, and one more
  sentence in its prompt: "Give your answer with the tool `answer` of the MCP server `agentpool-answer`."
  An answer that does not match is an error of the tool, so the agent can correct it.
- If it ends without an answer that matches, it is asked once more. After that the result is an error with
  what it said as text.
- Any schema will do, not only one for an object. One that is not valid, or refers to another file or
  address, is an error before an agent starts.
- An agent only takes MCP servers when it opens a session. A follow-up with another schema than before closes
  the session and opens it again, which an agent that can't do that refuses.
- If Claude Code or Codex asks for permission to use this tool, the answer is yes without asking anyone. The
  user is asked if another agent does.
- Agents start the tool's server themselves (`agentpool-mcp answer`, which only passes on to the
  running server). A remote agent has to support MCP over ACP for it.

## Pictures and sound

What an agent puts into its answer besides text comes as MCP image and audio content after the text, in the same order.
Each is also in a file, as a model that sees a picture can't write it to disk:

```text
session: 01a2b3
media: /home/me/.local/state/agentpool-rs/media/261230-154233120-1.png (image/png, 849 KB)
media: /home/me/.local/state/agentpool-rs/media/261230-154233121-1.png (image/png, 5.2 MB, only in the file)
```

- **Only in the file** is what has more than 3.5 MB, or would bring the result above 8 MB in all, those of
  [several](#several-at-once) agents together. The same goes for what isn't PNG, JPEG, GIF, WebP, WAV, MP3, Ogg or FLAC, such
  as SVG, which models don't take as a picture. The type is read from the data, not taken from the agent.
- With a `schema` the data stays the answer, and the files are in its `structuredContent` as
  `"media": [{"type": "image/png", "bytes": 848388, "file": "/..."}]`. A script gets the same, and no content.
- The server removes the files after a week, when it starts or saves another one, unless the folder is a link. Copy what you want to keep.

What the agent's tools have returned, such as a generated picture or a screenshot, is only named, as there can be many:

```text
media: /home/me/.local/state/agentpool-rs/media/261230-154233122-1.png (image/png, 849 KB, from the tool call: Image generation)
media left out: 2 that tools have returned earlier
```

- They are the last 10 of the prompt, 40 MB at most, from tool calls that began in it and succeeded. `media_left_out` is the number of the others, and `from` the title of the tool call.
- Without files that the agent has only read, what subagents do, and what is in the answer as well.

## What a prompt has used

An answer tells how full the context of its session is, so that you see whether there is room for a follow-up:

```text
session: 01a2b3
used: context 37.4k of 1.0M (4 %), 71.9k tokens by this prompt, session cost 0.005593 USD
```

`running_prompts` has the same for each prompt that runs, and so do scripts and answers after a schema:

```json
{"usage": {"context": 37388, "context_size": 1000000, "tokens": 71875, "session_cost": 0.005593, "currency": "USD"}}
```

- `tokens` are those of all calls of the model for this prompt, without subagents. Each call has the whole context as its input
  again, mostly from the cache, so they are many more than the context has.
- `session_cost` is what the agent says the session has cost so far, at API prices also with a subscription.
- What an agent doesn't tell is not there. Codex and Claude Code tell context and tokens after each call of the model,
  Antigravity the context, and the tokens at the end of a turn. Only Claude Code tells the cost, also at the end.
- What is left of the account's quota is in `agent_info`.

## Worktrees

With `"worktree": true` several agents can change the same repository at once, each in a folder of its own:

```text
session: 01a2b3
worktree: /home/me/.local/state/agentpool-rs/worktrees/project-261228-140311042 (made at 87468e2f1c)
commits, newest first:
3fd01b7 Fix the parser
diff with uncommitted changes:
diff --git a/src/parser.rs b/src/parser.rs
...
The uncommitted changes in /home/me/project were not in it.
```

- It starts at the `HEAD` of the repository of `cwd`, detached: there is no branch to clean up. If `cwd` is a
  subfolder, the agent works in the same one there.
- The diff has everything since then: commits, uncommitted changes and new files, but no files that git
  ignores. If it is longer than 10,000 bytes, only its statistics are shown.
- A worktree with changes stays until you remove it (`git worktree remove`). Take the commits over with
  `git cherry-pick` or `git merge` and their ID.
- One without changes is removed after the answer, with ignored files such as build folders. A follow-up in
  the `session` makes it anew in the same folder, at what is `HEAD` then. If the agent can't open its sessions
  again, it stays until the server ends.
- A follow-up goes on in the worktree by itself, whatever `cwd` it has. After a restart of the server the
  worktree is a folder like any other: give it as the `cwd`.
- Submodules are not checked out, and hooks such as `post-checkout` run as with any worktree. An agent
  whose sandbox can only write in its folder may not be able to commit, as the commits are in the
  repository; its changes are in the diff all the same.

## Install

Take `agentpool-mcp` for your system from the
[latest release](https://github.com/phil65/agentpool-rs/releases/latest) and put it on your `PATH`
(on Linux there is also `agentpool-mcp_*_amd64.deb` and `agentpool-mcp-*.x86_64.rpm`, in releases
after 0.10.0), or build it:

```bash
cargo install --git https://github.com/phil65/agentpool-rs agentpool-mcp
```

Then tell your client, here Claude Code:

```bash
claude mcp add --scope user agentpool -- agentpool-mcp
```

Or as a Claude Code plugin, which only registers the server (the binary has to be on `PATH`):

```bash
claude plugin marketplace add phil65/agentpool-rs
claude plugin install agentpool-mcp@agentpool-rs
```

## Agents

They come from the app's `agents.json` (on Linux `~/.config/agentpool-rs/agents.json`), or from the
file given with `--agents`:

```json
{
  "agents": [
    {"id": "codex", "name": "Codex", "source": {"type": "registry", "registry_id": "codex-acp"}},
    {"id": "claude", "name": "Claude", "source": {"type": "custom", "command": "claude-agent-acp"}},
    {"id": "gemini", "name": "Gemini", "source": {"type": "custom", "command": "agy", "args": ["acp"]}}
  ]
}
```

An agent that is turned off, in the app or with `set_agent_enabled`, has `"disabled": true` in the file.
It is not offered; `agent_info` only names it under `turned_off`. A running app
follows within seconds: it ends an agent that was turned off here, and starts one that was turned on.

An agent starts when it is first needed. If it was not used for 10 minutes, it ends and starts again when
it is needed; `--idle SECONDS` changes that time, and with `--idle 0` it runs until the server ends, usually with its
client. A turn that is still running then ends too.

That an agent has ended does not show: a `session` is opened again in its folder, with the `meta` it
was started with and the options that were set. The same goes for an agent that crashed or whose
profile was changed. An agent that can't open earlier sessions (some that speak ACP v1) keeps its
process once it was asked something.

## One server for all clients

Each client starts its own `agentpool-mcp`, and that its own agents. To have all clients use the same
agent processes, and to see and stop what runs for any of them, start a shared server:

```bash
agentpool-mcp serve
```

Nothing changes for the clients: their `agentpool-mcp` finds the shared server when it starts and
passes everything on to it. Without one it works alone, as before; `--alone` makes it do so in any
case.

- Tasks, answers and questions only go to the client they belong to. If a client ends, its prompts are
  cancelled; the agents stay for the others. `running_prompts` and `cancel_prompt` are about all clients.
- The agentpool-rs app shows what the shared server is doing, and can start and stop it: **Shared server**
  in its Agents Manager.
- The app also lists the sessions of the agents in its sidebar. You can open one, watch it live, answer what the
  agent asks, prompt, steer and cancel. The first answer counts, in the app or in the client. A client that
  can't ask its user leaves the question to the app if that is open; without it the answer is no, as before.
  What you add to a turn from there is named after the answer (`the user has added: …`).
- The agents run with the environment of the shared server, not with that of the client: `PATH`, API keys
  and proxies are those of the shell or program that started it. `--idle` also counts there.
- A shared server is for one file of agents (`--agents`) and one version. Clients with another file or
  version work alone, so restart it after an update. A second one for the same file does not start.
- It ends with Ctrl-C or SIGTERM. Its agents end with it, and so do the processes of its clients, which
  have to start their MCP server again (`/mcp` in Claude Code).
- It listens on 127.0.0.1, on a free port. The port and a random token are in a file that only you can
  read, in `~/.local/state/agentpool-rs` (macOS: `~/Library/Application Support/agentpool-rs`,
  Windows: `%LOCALAPPDATA%\agentpool-rs`). Without the token nobody gets in.

## Decision models

`decision_models` lists OpenRouter models without a key, plus local models in builds with
`local-decisions`. System One has no list. Give `search` to match all its words in the ID or
name. There are up to 50 entries per page. `total` counts matches. Pass `next_page` as `page`.
Use the returned `model` in `decide`. Prices are OpenRouter's decimal strings per token or request.
`values` only says whether a model takes value questions at all. For a wrong question type,
the error lists the accepted types when the provider supplies them.

`decide` asks several questions about the same text, JSON or images. Give it a
[decision-models request](../decision-models/README.md) and get its JSON response.
For example, `{"state":"Make a mesh","questions":{"mesh":{"type":"noul","instructions":"Needs 3D."}}}`
gives a probability in `answers.mesh.noul`. Check for a refusal or a missing answer too.
`files` adds PNG, JPEG or WebP images to `assets` by file name. Paths are absolute or relative to
`cwd`. Hosted models receive the state and images.

- An ordinary `model` ID goes to OpenRouter (default `~typesafe/jev-latest`). Store the key in
  the system keyring. On Linux with Secret Service, run this and enter the key at the prompt.

  ```sh
  secret-tool store --label='OpenRouter decisions' service agentpool-rs username decisions/openrouter
  ```

  The fallback is `OPENROUTER_API_KEY` in the server's environment. Prefer the keyring because
  agents inherit that environment.
- `system-one:<model>` uses `SYSTEM_ONE_BASE_URL` and optional `SYSTEM_ONE_API_KEY`. Text or JSON only.
- `local:<id>` needs a build with `--features local-decisions` and ONNX Runtime. The first call
  downloads weights. See the crate's README for sizes and memory use.

## Scripts

`run_script` runs a small JavaScript program on the server. It prompts agents, waits for what happens there and goes on,
without a model that waits with it:

```js
const done = await event("turn_ended", it => it.cwd === cwd && it.script !== script)
return (await ask({ agent: "codex", prompt: `Review the uncommitted changes. They were made for: ${done.text}` })).text
```

A script belongs to the server: with `agentpool-mcp serve` it goes on when its client is gone. All functions and events, and more
examples: [Scripts](https://phil65.github.io/agentpool-rs/scripts/). The engine is
[psychoscript](https://github.com/anomalyco/psychoscript).

Call any server tool with `await tools.name(request)`, for example
`await tools.session_activity({session})` or `await tools.mcp_servers()`. You get the first
text result, parsed if it is JSON. A failure throws. Use `ask` for the session ID and other
details of an answer. `agents` and `sessions` are still available, and `decide(request)` is
short for `tools.decide(request)`.

Like `running_prompts`, scripts see what runs for all clients of the server.

Use `script_trace` with the script `id` to get its source, calls and results, including the agents and sessions
behind each `ask` and the IDs of child scripts. The first page includes `source_hash`. When known, `visit`,
`parent` and `step` distinguish helper calls and loop rounds. A traced path can also include `branch`, `round`
and `catch` entries. A `visit` entry gives the function name and arguments when available. Its `via` tells
whether the parent called a helper or created an inline callback. Pass `next` as `after` and optionally `wait` in milliseconds to
follow it. Programs can display text, JSON or a picture from `media` with `const status = show(data)` and
`status.update(data)`. See [Watching a script](https://phil65.github.io/agentpool-rs/scripts/#watching-a-script)
for the fields, limits and visibility to other clients.

### Saved programs

Write a `.ts` or `.js` file in `scripts/` beside `agents.json` for all your folders, or in
`.agents/scripts/` in a repo. The repo's file wins for a given name, then `.ts` wins over
`.js` in the same folder. `scripts({cwd})` shows the files available there, including errors.
Listing compiles the files without running them. Check the path and read unfamiliar programs
first. They can call every tool, including tools that change settings.

A [hook](#hooks) can run a program from your own `scripts/` folder. For hooks and their named
children, the server only looks there, even when the session is in a repository.

A [prompt program](https://phil65.github.io/agentpool-rs/scripts/#prompt-programs) in your own
`scripts/` folder declares `meta.on: "prompt"`. It receives each `ask_agent` request as `args`
and can return a changed request before the server chooses an agent.

A [queue program](https://phil65.github.io/agentpool-rs/scripts/#queue-program) in your own
`scripts/` folder declares `meta.on: "queue"` and replaces the built-in default (up to 5 concurrent
prompts per agent, or one at a time across all agents when available memory drops below 10%).
`scripts` shows which queue program is active and includes the default source to copy. If a queue
program fails, all waiting prompts start without waiting and the error appears in `running_prompts`
and `scripts`.

For example, save this as `.agents/scripts/build-review.ts`. Among coding models with quota
left, it chooses the one with the most left. The review goes to a different maker.

```ts
export const meta = { about: 'Build a change and have another maker review it' } as const
export const input = {
  task: { type: 'string', minLength: 1 },
} as const
export const options = {
  pair: { type: 'array', items: { type: 'string' }, minItems: 2, default: ['codex', 'claude'] },
} as const
export const gives = {
  build: { type: 'object' },
  review: { type: 'object' },
} as const

export default async function buildReview({ task }, dice, { pair }) {
  const pick = { agents: pair, best: 'coding_agent', min: { quota: 1 } }
  const { models } = await agents({ pick, limit: 100 })
  const builder = models.sort((a, b) => b.values.quota - a.values.quota)[0]
  if (!builder?.vendor) throw new Error('No builder with known quota and maker.')
  const build = await ask({
    agent: builder.agent, options: { model: builder.model }, prompt: task,
  })
  const review = await ask({
    pick: { agents: pair, best: 'coding_agent', not_vendor: [builder.vendor] },
    prompt: `Review the changes for this task without editing files: ${task}\n${build.text}`,
  })
  return { build, review }
}
```

Call `run_script` with `{"name":"build-review","args":{"task":"Fix the parser."},"cwd":"/repo"}`.
Use `name` without the extension, or `code` for an inline program. Pass inputs and options
in one flat `args` object, for example `{"task":"Fix the parser.","pair":["codex","gemini"]}`.
The server checks them before the program starts. The declarations are plain data.

- `input` declares what the program needs. Each field is required unless it has a `default`
  or `optional: true`. A null input counts as missing. `scripts` lists the required names in
  `required` alongside the field schemas in `input`.
- `options` declares settings. Each needs a default. A name can appear in only one of
  `input` and `options`.
- `gives` describes the result. `scripts` lists it and the server does not check the result against it.

The function gets the checked input, `undefined` for dice, and the settings. The settings are
also available as `set` throughout the file. Programs without an `input` export still receive
the settings as their first argument too.

Use `await run("build-review", {task})` in another program to get the full result.
The child inherits the folder. `running_prompts` shows its `name` and the `parent` script ID.

### MCP servers in scripts

`await mcp(name)` connects to a [named server](#named-mcp-servers) on first use. Call a tool
with one object of arguments, or omit it for no arguments. `Object.keys(camera)` lists the
tools. Each function has `description` and `inputSchema` properties.

For example, save this as `.agents/scripts/inspect.ts` for a server called `camera` with
a `take_picture` tool. Give the program an agent that accepts pictures and a question.

```ts
export const meta = { about: 'Take a picture and ask an agent about it' }
export const input = {
  agent: { type: 'string' },
  question: { type: 'string' },
}

export default async function inspect({ agent, question }) {
  const camera = await mcp('camera')
  const shot = await camera.take_picture()
  const file = shot.media[0].file
  return (await ask({ agent, prompt: question, files: [file] })).text
}
```

A tool gives its structured result if present. Otherwise text blocks are joined with newlines
and parsed if they form JSON, or returned as text. No content gives `null`. A tool error throws
with its text. With pictures or sound the result is `{ value, media }`, where `value` is the
usual result and `media` lists files with `type`, `bytes` and `file` as in `ask`. Files stay for a week.

A script can use all named stdio and Streamable HTTP servers. ACP presets need an agent.
Stdio processes run in the script's folder. The client offers that folder as its only MCP root,
rejects sampling and declines elicitation. Keyring values go to the server and are masked
before the script sees the reply.

Calls in a script share one connection per name. `run()` starts a separate script with its own
connections. `running_prompts` lists the names under `mcp_servers`. Connections close and stdio
processes stop when the script finishes, fails or is cancelled. If a server exits, start a new
script to reconnect.

## Hooks

A hook is a jq filter on every ACP message between client and agents, and what happens when it fires: refuse a
permission, run a command when a turn ends, add something to each prompt. They are in `hooks.json` next to
`agents.json` and count for all agents in the server and app.

In the MCP server you can give a hook a saved `program` instead of a command to `run`.
It gets the entire hook input as `args`, including `match`, regardless of its input declarations.
Return the same JSON object a command would print. The usual `wait` and `timeout` apply.
Questions are cancelled. See [Hooks](https://phil65.github.io/agentpool-rs/hooks/) for examples.

`try_hook` uses the last messages of each agent, up to 4 MB, which are kept in memory only. Like
`running_prompts`, it shows those of all clients of the server.

## ACP messages

`acp_log` shows the JSON-RPC messages that crossed the agent connection, newest last. For example,
`{"agent":"codex","session":"01a2b3","method":"session/prompt","from":"client"}` shows the
prompts as sent, after hooks have had their say. Leave out `from` for the replies too, or use
`"agent"` for only what came back. Leave out `session` for the whole agent. A v1 agent's messages
are in v1. They can contain secrets.

The server keeps up to 4096 messages or 4 MiB per agent in memory, even after an idle agent
ends. `lost` counts those evicted since the server started. A call shows up to `max_bytes` bytes
(default 40000, range 512 to 200000). A single message too large to show gets `omitted_bytes`.
If `more` is true, pass the first `number` as `before` for older matches. Pass `latest` as
`since` to see what came after this call.

Use `acp_send` only for debugging or to try unstable or extension methods. For example,
`{"agent":"codex","method":"session/options","params":{"cwd":"/repo"}}` asks the agent directly.
Give a v2 method even for a v1 agent. The usual hooks and version translation apply.
The server starts the agent if needed and waits up to 60 seconds for the reply.

- `response` is the JSON-RPC reply, including errors. `notifications` are those from the same
  agent up to that reply, including other sessions. The reply takes precedence within `max_bytes`
  (same limits as above). `omitted_notifications` counts those left out. A reply too large gets
  `omitted_response_bytes`. With `"notification":true`, the server queues the message and
  returns at once with `response` null and an empty list.
- A raw call can change files and sessions. Avoid sessions in use. The server doesn't register
  a raw session for follow-ups. A raw prompt doesn't appear in `running_prompts` and
  `cancel_prompt` can't stop it. Its reply can come on acceptance, long before the answer.
  See `acp_log` for what comes later.
- Permission questions still go through hooks and the usual handlers. A raw prompt has no
  permission grant from `agents.json` of its own and no MCP caller to ask. A viewer can still
  answer. With nobody to answer, the server refuses.

## Past sessions

`past_sessions` looks into the conversations that Claude Code, Codex, Antigravity, OpenCode 2 and Zed keep on
this computer, whoever started them. [tracestore](https://github.com/phil65/tracestore) reads them where the
agents have them, without an index, and changes nothing. "Where was the login fixed?":

```json
{"text": "login", "folder": "/home/me/project", "since": "7d"}
```

```json
{"sessions": [{
  "agent": "claude", "id": "0b9f...", "title": "Fix the login", "cwd": "/home/me/project",
  "started_at": "2026-12-24T09:00:00Z", "updated_at": "2026-12-24T09:05:12Z", "message_count": 42,
  "usage": {"input": 310, "output": 9120, "cache_read": 1250400, "cache_write": 80100},
  "matches": [{"message_id": "u1", "role": "user", "timestamp": "2026-12-24T09:00:00Z", "excerpt": "The login fails"}],
  "ask_agent": {"agent": "claude", "session": "0b9f...", "cwd": "/home/me/project"}
}]}
```

- **Filters**: `agents`, `id`, `folder`, `text` (with `tools` also in what tools got and gave), `since` and
  `until` ("7d", "12h", a date or a time), `subagents`. The last active sessions come first.
- **`ask_agent`** has the arguments to go on in the session with the tool of that name. It is there if an
  agent in `agents.json` can open it, known by how that is started: Claude Code, Codex, Antigravity
  (`agy acp`) or OpenCode. Without a `cwd` in it, the session's folder is gone, and Claude Code or Codex can go
  on in another one.
- **What can't go on**: subagents, sessions of Zed, and archived ones of Codex (`codex unarchive <id>` brings
  them back). Nor can those of Antigravity and OpenCode whose folder is gone.
- An agent that keeps its sessions elsewhere (`CLAUDE_CONFIG_DIR` or `CODEX_HOME` in its environment) isn't
  offered for those found here, and its own are not found.
- **Results are cut** at 40 KB, at the `limit`, and after 30 seconds. `stopped` says which it was (`size`,
  `limit`, `timeout`), and `next_offset` is the `offset` to go on with.
- What can't be read is in `errors`. Each call has a process of its own, which ends if it is cancelled.

### With jq

With `jq`, that filter runs on each session, by default on the last 100. What it gives is in the `outputs`; sessions
without any are left out:

```json
{"jq": ".messages[].parts[] | select(.type == \"tool_result\" and .is_error) | .name", "since": "2026-12-24"}
```

```json
{"sessions": [{
  "agent": "claude", "id": "0b9f...", "title": "Fix the login", "cwd": "/home/me/project",
  "updated_at": "2026-12-24T09:05:12Z", "outputs": ["Bash", "Edit"],
  "ask_agent": {"agent": "claude", "session": "0b9f...", "cwd": "/home/me/project"}
}]}
```

The tool's description has the shape of a session in short,
[tracestore's README](https://github.com/phil65/tracestore#jq-over-all-sessions) all of it. An error in one session
ends the outputs of that one only. One that has more outputs than fit is `cut`: get the others with its `id` and a
narrower filter, such as `[.messages[]][50:][] | …`.

Many messages with the role `user` are from other agents or notices of the program. Claude Code says which are not:
`.messages[] | select(.author == "person") | .text` is what was typed.

### What was used

`usage` sums up the tokens by agent, model and time (`hour`, `day`, `month` or `total`), subagents included, for the last 7 days or
`since` a time:

```json
{"usage": "day", "since": "2d", "agents": ["claude"]}
```

```json
{"since": "2026-12-26T14:03:11Z", "usage": [
  {"time": "2026-12-28", "agent": "claude", "model": "claude-opus-5-6", "responses": 212,
   "input": 1904, "output": 88120, "cache_read": 20415200, "cache_write": 912000}
]}
```

- Times are in the time zone of the computer. They count by whole hours, so an `until` of 10:30 has all until 11:00. `input` leaves out what was read from or written to the cache.
- They are tokens, not money: `agent_info` has the API prices of the models of an agent.
- Zed only tells what a thread has used in all; it counts where the thread was last active.
- The tokens of one session or folder are in `.usage` for `jq`.

## Steer and queue

A session has one turn at a time. A prompt for one that works already needs a `delivery`, or is an error:

- **`steer`** brings it into the running turn: "leave the good ones alone", "that file has changed". The agent
  reads it at its next step. The call returns as soon as the agent has it, with `delivered: steered`, and what the
  agent makes of it comes with the answer of the prompt that runs. Leave out `options`, `schema`, `meta`,
  `worktree` and the [session setup](#session-setup). If the agent takes no prompt at that point, for example
  as it waits for a permission, the call is an error, and nothing is queued.
- **`queue`** waits until the turn is over, also if that fails or is cancelled, and then has a turn and an answer of
  its own. Several wait in order. Cancelling the call takes it back. If the agent's process ends, those that
  wait for it fail, too.

If nothing runs, both are ordinary prompts. It doesn't matter who has asked what runs: all clients of a shared
server can steer it. `delivery` in `agent_info` tells what an agent can have.

`queue` always works, as the server holds the prompt. ACP v2 lets a client send a prompt during a turn, too, but
leaves it to the agent whether that steers or waits, and has no way yet to tell or to ask for it
([a draft](https://github.com/agentclientprotocol/agent-client-protocol/pull/1261) has these two words). So `steer` is there for
agents that tell of the extension `_session/steering` (Codex, Claude Code in v1), and for Claude Code in v2, where
a prompt during a turn is known to steer. For others, such as Antigravity, it is an error: nothing is cancelled
for it, and it is not queued instead.

A prompt that reaches the agent just after the end of the turn can begin a new one there. That belongs to the prompt
that ran: its answer comes when both are done, with all the agent has said. So a steered turn ends up to two seconds later
than the agent says, as the server waits whether it goes on.

## Running prompts

`running_prompts` shows what is going on, oldest first:

```json
{
  "prompts": [{
    "agent": "codex", "session": "01a2b3", "client": "claude-code", "cwd": "/home/me/project",
    "since": "2026-12-28T14:03:11+01:00", "seconds": 312, "waits_for_answer": true,
    "prompt": "Review the last commit. Look for races and for…"
  }],
  "agents": [{"id": "codex"}, {"id": "gemini", "idle_seconds": 95}]
}
```

`waits_for_answer` means that the agent has asked the client's user something, `queued` that the prompt waits
for others in its session, and `steered` lists what has come into its turn since, with the time. A prompt without a
`session` is still being started. `cancel_prompt` takes the `agent` and the `session`; whoever asked
gets an error that says so, and can go on in the session.

If there are [scripts](#scripts), `scripts` lists them, also those that ended in the last day:

```json
{"scripts": [{
  "id": "script-3fa9c1d2", "state": "running", "client": "claude-code", "cwd": "/home/me/project",
  "since": "2026-12-28T14:01:00+01:00", "seconds": 443, "code": "const done = await event(…",
  "waits_for": ["event turn_ended"]
}]}
```

`cancel_prompt` ends one with its `id` as `script`.

## Session activity

Give `session_activity` the `session` from `running_prompts` or `ask_agent`. If two agents have the same
session ID, give the `agent` too. Here is what `{"session":"session-1"}` gives with the example agent.

```json
{"state":"running","plans":[{"id":"work","items":[{"status":"in_progress","text":"Test"}]}],"usage":{"total":1300,"new_input":200,"output":100,"cache_read":1000},"terminals":[{"id":"term","command":"cargo check"}],"answer":"Checking.","mark":1,"files_changed":["/a.txt"],"calls":[
{"call":"edit","title":"Edit a.txt","status":"completed","input":{"path":"/a.txt"}},
{"call":"check","title":"Check","status":"running","input":{"command":"cargo check"}}
]}
```

- The prompt is `running`, `waiting` (with the `question` if known) or `ended`. You get the last 1500 characters of
  the answer and the last 50 calls in order. `earlier_calls_omitted` says how many more there were.
  Inputs over 200 characters and errors over 8000 end in `…` and the size in bytes. Only failed calls
  show their output here.
- `files_changed` includes deletions. The server takes paths from completed calls, diffs and shell
  commands. It doesn't check the files on disk. When the agent reports cache reads, `new_input`
  is input less `cache_read`. Otherwise you get `input` if known.
- To poll, give the last `mark` as `since`. You get appended text, new or updated calls and changes to
  the other fields. A cleared field is `null`. With no changes you get just the mark. A new prompt
  gives a fresh view. The server remembers the last 32 distinct marks per session.
- For one call's input and output as held in the thread, use e.g. `{"session":"session-1","call":"check"}`.
  Over 32000 bytes you get a `part`. Give back `next_offset` as `offset` until there is no more.
  Join the parts and read the result as JSON. Large binary data may already be abbreviated.

The thread lasts until the session closes, the server drops or replaces the agent, or the server exits.
Reading it leaves the idle timer alone. By default an agent that can reopen sessions ends after 10 idle
minutes (`--idle 0` keeps it). For older sessions or a `jq` filter, use `past_sessions` with the ID
as `id`.

## Limits

- ACP v1 lists models and modes only for a session, so `agent_info` opens one in an agent that
  speaks v1 and closes and deletes it again. If the agent can't delete, it may stay in its list.
- On MCP 2026-07-28, only clients with tasks can be asked. Without them the agent's permission
  requests are refused.
- An agent's `accepts` is what it says of itself. A model's is what the model can do: the agent may
  still not pass it on, and ACP has no content type for video. A video is
  attached as a link to the file.
- Not every agent tells its quota over ACP. Antigravity is asked with `agy -p /usage`, if the agent's command is
  `agy`. Claude Code tells it with a subscription, not with an API key, and only while it has a session: one is
  opened for it and closed again. If an agent does not answer in 6 seconds (Antigravity: 10), what it told
  before is shown, with `quota_is_old`.
- Agents say little about their models. The rest comes from [models.dev](https://models.dev), asked
  for at most once a day (without a network it is missing), and is not known for every model. Its
  prices are those of the API, not of a subscription.
- Scores and speed come from [OpenRouter](https://openrouter.ai)'s list, asked for at most once a day
  too, and most models lack some or all of them:
  - `scores` are the indexes of [Artificial Analysis](https://artificialanalysis.ai), the best a model
    reached with any reasoning effort. Small differences mean little.
  - `design_arena_elo` is from [Design Arena](https://www.designarena.ai), where people choose the
    better of two results. It is only comparable within a category.
  - `faster_than_percent` compares the tokens per second of the models on OpenRouter. In your
    subscription a model can be faster or slower.
- `claude -p` cancels a background task that asks something.
- `claude-agent-acp` uses `ANTHROPIC_API_KEY` if it is set. It then pays by use and tells no quota. To
  use the subscription, add the line `ANTHROPIC_API_KEY=` to the agent's environment in the app, or
  `"env": {"ANTHROPIC_API_KEY": ""}` to its `source` in `agents.json`.
- An agent that needs a login can't be logged in from here: use its own command or the app.
- Remote agents don't get the app's local tools; they work on their own machine.
