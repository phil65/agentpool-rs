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
