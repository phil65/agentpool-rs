# Tools for agents

The app can offer agents tools of its own over MCP. All of them are off until you switch them on.

## The workspace

Switch on **Built-in agentpool-workspace MCP** in **Session Context & MCP Servers** (++ctrl+shift+m++). Connected agents can then
use `agentpool-workspace`:

| Tool | |
|---|---|
| `list_connections`, `list_sessions`, `read_session` | see what is open and read other sessions |
| `list_agent_profiles` | the agents you configured |
| `open_file_in_viewer`, `open_session_in_split` | show you something |
| `notify_user` | send a notification |

**Allow cross-agent delegation** adds `ask_agent` and `cancel_agent_task`: an agent hands a task to
another one, and you watch it in a split pane. An agent that was asked can't delegate further. If the other
agent has [Local tools](#this-machine-for-remote-agents) and is started for the task, it can only be given a
folder inside yours. If you use its connection with Local tools later, it continues in your folder.

## This machine, for remote agents

A remote agent's own tools act on *its* machine. With **Local tools** in the agent's profile it also
gets `agentpool-local`, with `read_file`, `list_directory`, `write_file`, `edit_file` and `run_command`
on yours.

- File access is limited to the folder the app was started in or with (`--cwd <folder>`); symlinks are
  resolved first. If you open a session that the agent lists for another folder, that folder stays closed.
  To let the agent work there, start the app with it.
- Writes and commands ask you first, once or for the rest of the connection.

!!! warning "Leave approvals to the agent"

    This second switch drops those questions. Only use it for an agent you trust.

The agent has to support MCP over ACP; if it doesn't, the app says so.

## Your own MCP servers

The same sheet holds presets for other MCP servers (stdio or HTTP), and can add them from the official MCP
Registry. They are passed to agents that support it when a session starts.

## Your agents, without the app

`agentpool-mcp` is a separate MCP server that offers the agents you set up here to other coding agents, for
example Claude Code: `agent_info` and `ask_agent`, in the background if the client supports MCP tasks.
An agent can get a git worktree of its own, and the answer then has its commits and the diff,
and its answer can be data after a JSON Schema instead of text.
They can name an agent or have the best model picked by scores, speed, API price and remaining quota, or several
models of different makers for the same prompt, see and
cancel what is running (`running_prompts`, `cancel_prompt`), write [scripts](scripts.md) that prompt agents, wait and decide on the server (`run_script`), watch their calls and updates (`script_trace`), turn agents on and off
(`set_agent_enabled`), search and query the conversations that Claude Code, Codex, Antigravity, OpenCode and
Zed keep on this computer, also with jq, sum up their tokens and go on in one of them (`past_sessions`), and write [hooks](hooks.md) (`hooks`, `set_hook`, `try_hook`). An agent that was not used for 10 minutes ends, and starts again when it is needed.
Each client has its own agent processes, unless you start `agentpool-mcp serve`: then all of them use the
same ones, with nothing to change in the clients.
Agents that only speak ACP v1, such as Gemini (`agy acp`) and `opencode acp`, work too. It is in each [release](https://github.com/phil65/agentpool-rs/releases/latest), see [its README](https://github.com/phil65/agentpool-rs/tree/main/crates/agentpool-mcp).

## Waiting for a result

Use `wait_for` in place of a shell loop or `gh pr checks --watch`. Give a positive `timeout` in
**milliseconds**, as in a script's `event`, and optionally a `label`. Each row is a complete call.

| Wait for | Arguments |
|---|---|
| A pull request's checks to finish | `{"ci":{"repo":"owner/name","pr":98},"timeout":1800000,"label":"CI of #98"}` |
| A process to exit | `{"process":{"pid":12345},"timeout":60000}` |
| A line in a log | `{"file":{"path":"/tmp/build.log","contains":"^Ready on [0-9]+"},"timeout":120000}` |
| A server to return HTTP 200 | `{"http":{"url":"http://127.0.0.1:8080/health","status":200},"timeout":60000}` |
| A release to appear | `{"package":{"registry":"pypi","name":"example","version":"1.2.3"},"timeout":900000}` |

Combine different sources in one call to get the first match. For example, a script can wait for
a service to start accepting requests or for its process to exit.

```js
const answer = await tools.wait_for({
  http: {url: "http://127.0.0.1:8080/health", status: 200},
  process: {pid: 12345},
  timeout: 60000,
})
return answer
```

An HTTP match might give the following answer.

```json
{"state":"matched","source":"http","id":"wait-a32cf0a7d1149931","since":"2027-01-02T09:00:00.000Z","data":{"status":200}}
```

The server checks each source immediately and waits between probes.

- **CI** checks every 30 seconds using the server's `gh` login on GitHub.com. Install a recent GitHub CLI
  and run `gh auth login` first. Instead of `pr`, use `"run":123456` for the jobs of one run, or
  `"ref":"main"` for a branch or commit. With `ref` you can add `"workflow":"CI"` for one workflow by name.
  An empty list stays pending. Once all checks finish, `data` has `passed` and `checks` with each
  check's `name`, `workflow`, `state` and `link`. External statuses can lack a workflow or link.
  A failed check is a match with `passed:false`. A missing CLI or login is a tool error.
- **Process** checks every 500 ms. The result gives the `pid` and `already_gone`, true if it was absent
  at the first check. The server compares start times on Linux and macOS. On Windows it can only
  compare the image name, so it can miss reuse by the same program.
- **File** checks every 500 ms. Omit `contains` for existence alone. Relative paths start in the caller's
  working directory. With a [Rust regular expression](https://docs.rs/regex/#syntax), the server scans
  existing lines of a regular file, then reads appended bytes. It returns `path`, `line` and the one-based
  `number`. Lines can be up to 1 MiB. Use an append-only log. In-place rewrites can be missed.
- **HTTP** tries a GET every two seconds with a ten-second request limit. The first response counts,
  including a redirect or an error, unless you give `status`. Redirects are never followed.
- **Package** checks every 30 seconds. Give `pypi`, `crates` or `npm` and the exact version as published.
  The result repeats the registry, name and version.

### Joining or cancelling

`running_prompts` lists `waits` with their IDs, labels, clients, sources, start times (`since`),
deadlines and last observations (`last`). It omits URL queries. All clients on this server can read
the result, including a matched log line. Use this server only with clients you trust.

- `"state":"timeout"` is an ordinary answer. Check `last` to see what happened, for example `last.ci.checks`.
  A probe still on its first request can have no observation yet.
- Clients with MCP tasks get a task. Scripts await the result directly. For a client without tasks, after
  90 seconds the call returns `"state":"still waiting"` with `id`, `since`, `deadline` and `last`.
  Use `wait_for` with just `{"id":"wait-a32cf0a7d1149931"}` to join again or read the finished result.
  The original deadline stays in effect.
- Disconnecting or cancelling the MCP task detaches the caller. To end the wait for everyone, any client
  can call `cancel_prompt` with `{"wait":"wait-a32cf0a7d1149931"}`. The answer to waiting clients has
  `"state":"cancelled"` and `by` names the cancelling client. Scripts receive
  [`wait_ended`](scripts.md#events) with `id`, `label` and `answer` on every terminal outcome.
- Use `agentpool-mcp serve` to keep waiting after a client exits. A standalone server exits with its client.
  Results stay in memory for up to a day, up to 200 finished waits and 64 MiB of answers.
  **A server restart loses all waits and results.**
