# Agents

Open the **Agents Manager** (++ctrl+shift+a++, on macOS ++cmd+shift+a++) to add, edit and connect
agents. The one you set as default connects when the app starts; you can switch that off in the settings.

| Kind | What you give |
|---|---|
| Custom | a command, its arguments and environment variables |
| Registry | an agent from the official ACP Registry; the app downloads it (checksums verified) or runs it with `npx` / `uvx` |
| Remote | a `ws://`, `wss://`, `http://` or `https://` address, with an optional bearer token and headers |

The registry tab shows whether an agent can run here: `Ready`, `Not on PATH`, or `Needs npx` / `uvx`.

**Edit** on a saved profile opens it in the form; saving replaces it and keeps its id and default
options. Values in the system keyring (bearer token, secret env vars and headers) show as
`••••••••` and stay as they are unless you type a new value; a registry profile's name and
environment can be changed.

The agent's session options (model, mode, and whatever else it offers) sit under the prompt, each
with an icon for its kind; hover one for its name and the agent's description of it.

## From the command line

| Option | |
|---|---|
| `--agent "CMD"`, `-a "CMD"` | connect to this command at the start |
| `-- CMD ARGS...` | the same, without quoting |
| `--cwd DIR` | working directory of new sessions (default: the current one) |
| `--debug`, `-d` | print a debug log |
| `--demo[=SCENE]` | sample data instead of an agent: `full`, `split`, `split-agents`, `overlays`, `subagent`, `palette`, `agents`, `setup`, `settings`, `disconnected` |
| `--theme light`, `--theme dark` | theme of the demo |

`ACP_AGENT` sets the agent command when no option does. `RUST_LOG` sets the log filter.

## When something goes wrong

The **ACP Debug Log** (++ctrl+shift+d++) shows every message to and from the agent, with a filter and
a search field.
