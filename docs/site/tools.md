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
