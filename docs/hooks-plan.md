# Hooks on ACP messages

Status: built (2026-12-28), all three steps. What a hook is and can do: [the docs page](site/hooks.md),
which is also the reference for agents. This page has the why.

A hook has one trigger: a jq filter that sees every ACP message, in both directions. No list of event
names, no condition classes. The people who write hooks here are mostly agents, so the filters may be
powerful and ACP itself is the vocabulary: a new kind of message works without new code.

agentpool (Python) has four events (`pre_run`, `post_run`, `pre_tool_use`, `post_tool_use`) and a class
per kind of condition. There, the hooks do not see the own tools of ACP agents.

## Where

- `agentpool-core/src/hooks/`: the engine (file, filter, command, answer). It knows nothing of ACP, so that
  MCP events can be a second source later.
- `agentpool-core/src/services/agent/client/hooked/`: a transport wrapper around `V1Compat`. So the hooks see
  raw JSON-RPC messages, always in the form of ACP v2, also of v1 agents, and work the same in the app, in
  `agentpool-mcp` and in its shared server. An agent process has one connection, so a hook runs once.
- `agentpool-service/src/hooks.rs`: the tools `hooks`, `set_hook` and `try_hook`.
- `src/state/hooks.rs` and `src/ui/modals/hooks.rs`: the tab in the app's agents dialog. It shows, turns off and deletes; hooks are
  written in the file or by agents. The tests there run hooks on the app's own connections.

## Decided while building

- **All messages can be held and changed**, not only requests as first planned: it took no more code, and nobody
  has to know which ones can't. Only requests can be answered or refused.
- **Order**: one lane for each direction of a session. A held message holds what comes behind it there. What
  belongs to no session waits for nothing.
- **`session/cancel`** goes on at once. A held permission question is then answered with `cancelled`, other
  questions and prompts with an error; other held messages go on. `$/cancel_request` for a request that is still
  held is answered here, and the other side never hears of either.
- **A cancel by a hook** only counts for the turn its message was in: one that comes too late does not end the
  next turn.
- **`text`** is only there on the `idle` that ends a turn, so `.text` alone is the end of a turn.
- **Without `wait`**, the runs of one hook in a session come one after the other: a log stays in order, and a
  hook on every chunk of text starts no thousand processes.
- **jq is a small copy** of how tracestore stops filters (`hooks/jq.rs`), not its crate: that always brings SQLite
  with it. Not stoppable, and the end of the process: one step that needs huge memory (`"x" * 1e13`). Fine for the
  user's own filters.
- **A filter has 2 s** for a message. One that takes longer three times is off until the file changes, as each
  message would wait for it.
- **Nothing of a message in the logs**, also not what jq or a command says about it. The outcome of the last runs is
  in memory, for the tool `hooks`.
- **Messages to try filters on** are only kept by `agentpool-mcp`, in memory: up to 4 MB for each agent, of a text in
  chunks only the last one.

## What it costs

For one chunk of text, on a busy machine, on top of the 0.05 to 0.1 ms that the test itself takes
(`cargo test -p agentpool-core cost_of -- --ignored --nocapture`):

- Without hooks: too little to measure. For each message there is a look at whether the file has changed; all else is only done if there are hooks.
- To keep the last messages (`agentpool-mcp`): less than 0.02 ms.
- With hooks: 0.25 to 0.5 ms, with ten about the same as with one. Most of it is the thread with a large stack that
  each message gets for its filters; threads that stay would save some of that, if it ever matters.

## Open

- MCP events as a second source.
- Filters can be tried on real history: tracestore turns past sessions into ACP v2 messages (`acp::replay`).
  Permission questions are not in it.
- Whether a hook can also prompt an agent directly instead of a command. A command can do it already.
