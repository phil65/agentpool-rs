# Agents

Open the **Agents Manager** (++ctrl+shift+a++, on macOS ++cmd+shift+a++) to add, edit and connect
agents. The one you set as default connects when the app starts; you can switch that off in the settings.

| Kind | What you give |
|---|---|
| Custom | a command, its arguments and environment variables |
| Registry | an agent from the official ACP Registry; the app downloads it (checksums verified) or runs it with `npx` / `uvx` |
| Remote | a `ws://`, `wss://`, `http://` or `https://` address, with an optional bearer token and headers |

The switch of a saved agent turns it off: it ends, its tabs close, and neither the app nor
[`agentpool-mcp`](tools.md) offers it until you turn it on again. Its settings and secrets stay. The app also follows what others
change in `agents.json` while it runs, such as an agent turned off through `agentpool-mcp`.

The registry tab shows whether an agent can run here: `Ready`, `Not on PATH`, or `Needs npx` / `uvx`.

**Edit** on a saved profile opens it in the form; saving replaces it and keeps its id and default
options. Values in the system keyring (bearer token, secret env vars and headers) show as
`••••••••` and stay as they are unless you type a new value; a registry profile's name and
environment can be changed.

The agent's session options (model, mode, and whatever else it offers) sit under the prompt, each
with an icon for its kind; hover one for its name and the agent's description of it.

## Permissions

What an agent asks permission for is yours to allow. If you trust one, write `"permissions": "allow"` into its entry in
`agents.json`, which is in the [settings folder](settings.md):

```json
{"id": "gemini", "name": "Gemini", "permissions": "allow",
 "source": {"type": "custom", "command": "agy", "args": ["acp"]}}
```

It then gets every permission without a question, here and in `agentpool-mcp`, **and does all that your account may, outside of
its folder too**. Questions, links and the approval of a plan still come to you, and what a [hook](hooks.md) refuses stays
refused; if one fails, you are asked. It counts from the next request on. [More](https://github.com/phil65/agentpool-rs/tree/main/crates/agentpool-mcp#permissions)

## Settings for every session

`"meta"` in an agent's entry is sent with every session that is opened for it, as `_meta` of ACP's `session/new` or
`session/fork`: the agent's own settings, which an agent ignores where it doesn't know them. A second entry for the same
program makes a variant, for example a Claude Code without your settings, memory and other MCP servers:

```json
{"id": "claude-clean", "name": "Claude Code, clean",
 "source": {"type": "custom", "command": "npx", "args": ["-y", "@agentclientprotocol/claude-agent-acp"]},
 "meta": {"claudeCode": {"options": {"settingSources": [], "strictMcpConfig": true,
                                      "env": {"CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1"}}}}}
```

The `meta` of a prompt (`ask_agent`, `ask` in a script) is laid over it: objects are merged, any other value replaces
the entry's. `agent_info` shows an entry's `meta`. It is read by `agentpool-mcp`; the app keeps it when it saves the
entry, but does not send it yet. No secrets in it: the file is plain text.

**Auto-approve** of a registry agent goes further: it starts the agent with a flag of its own, which can also turn its sandbox off.
What the app's [Local tools](tools.md#this-machine-for-remote-agents) ask is a setting of theirs.

## The shared server

[`agentpool-mcp`](tools.md#your-agents-without-the-app) gives your agents to other programs. If they share one
`agentpool-mcp serve`, the **Shared server** tab shows what it is doing: the running prompts with the program
that asked, their folder and session, how long they run and whether they wait for an answer, the
[scripts](scripts.md) with what they wait for and what they have logged last, and the
agents that have a process. You can cancel a prompt or a script, stop the server, or start one if
`agentpool-mcp` is next to the app or on your `PATH`. A server started there goes on when you close the app,
and its agents run with the app's environment.

While a shared server runs, the sidebar also lists the sessions its agents were asked in, under **Shared server**: what each
is about, for which program, and whether it runs or needs an answer. Click one to load it, and follow it live
like your own:

- **Answer** what the agent asks. It is asked here and in the program that has begun the session, and the first answer
  counts. If that program can't ask you, the agent waits for your answer here.
- **Prompt, steer or cancel.** The program that waits for the answer is told what you have added to its turn,
  or that you have cancelled it.
- **Close the tab or the app** whenever you like: the session goes on. One that has ended stays in the list as long as the
  server keeps it, up to 100 for each agent, and goes on with your next prompt.

A new session is always one of the app's own agents.

## Hooks

The **Hooks** tab shows your [hooks](hooks.md), which look at the messages between the app and its agents.

## From the command line

| Option | |
|---|---|
| `--agent "CMD"`, `-a "CMD"` | connect to this command at the start |
| `-- CMD ARGS...` | the same, without quoting |
| `--cwd DIR` | working directory of new sessions (default: the current one) |
| `--debug`, `-d` | print a debug log |
| `--list-scenes` | print the built-in headless demo scenes |
| `--snap FILE --scene SCENE` | render a built-in demo scene headlessly to PNG (`--theme dark` / `--theme light`) |

`ACP_AGENT` sets the agent command when no option does. `RUST_LOG` sets the log filter.

## When something goes wrong

The **ACP Debug Log** (++ctrl+shift+d++) shows every message to and from the agent, with a filter and
a search field.
